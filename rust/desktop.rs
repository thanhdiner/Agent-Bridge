use std::{ffi::c_void, mem::size_of, time::Duration};

#[path = "desktop_output.rs"]
mod output;
#[path = "desktop_reads.rs"]
pub(crate) mod reads;
#[path = "desktop_sessions.rs"]
pub(crate) mod sessions;

#[path = "desktop_feedback.rs"]
pub(crate) mod feedback;

#[path = "desktop_holds.rs"]
pub(crate) mod holds;
#[path = "desktop_input.rs"]
mod input;
#[path = "desktop_process.rs"]
mod process;
#[path = "desktop_clipboard.rs"]
mod protected_clipboard;
#[path = "desktop_shell.rs"]
pub(crate) mod shell;
#[path = "desktop_snap.rs"]
mod snap;
#[path = "desktop_wait.rs"]
mod wait;

use arboard::{Clipboard, Error as ClipboardError};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT, WPARAM},
        Graphics::{Dwm::*, Gdi::*},
        System::{
            Diagnostics::ToolHelp::*,
            RemoteDesktop::ProcessIdToSessionId,
            Threading::{AttachThreadInput, GetCurrentThreadId},
        },
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::BOOL,
};

use crate::{
    tools::{ToolError, ToolResult, parse, sha256, within},
    uia,
};

pub fn enable_physical_coordinates() {
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

pub fn wait_for(mut args: Value) -> ToolResult {
    args["strictWait"] = json!(true);
    if args["timeoutMs"].as_u64().unwrap_or(10000) > 30000 {
        return Err(ToolError::invalid("wait_for timeout up to 30000 ms"));
    }
    if ["name", "automationId", "nameContains", "controlType"]
        .iter()
        .any(|k| args[*k].is_string())
    {
        if args["processName"].is_string() || args["titleContains"].is_string() {
            return Err(ToolError::invalid(
                "Use windowHandle for UIA, processName/titleContains for window waits",
            ));
        }
        if !matches!(
            args["condition"].as_str().unwrap_or("exists"),
            "exists" | "not-exists" | "enabled" | "disabled" | "focused"
        ) {
            return Err(ToolError::invalid("Unsupported wait_for condition"));
        }
        let hwnd = handle(
            args["windowHandle"]
                .as_str()
                .ok_or_else(|| ToolError::invalid("UI waits need windowHandle"))?,
        )?;
        if !args["expectedProcessId"].is_number() {
            args["expectedProcessId"] = json!(pid(hwnd));
        }
        let mut data = uia::execute("UiWaitCommand", args)?;
        data["processId"] = json!(pid(hwnd));
        Ok(data)
    } else {
        args["processId"] = args["expectedProcessId"].clone();
        wait::execute("WindowWaitCommand", args)
    }
}
pub fn execute(command: &str, args: Value) -> ToolResult {
    scoped(command, args, None)
}
pub fn scoped(command: &str, args: Value, legacy: Option<&holds::Legacy>) -> ToolResult {
    match command {
        "WindowListCommand" => window_list(parse(args)?),
        "WindowFocusCommand" => {
            let args: WindowArgs = parse(args)?;
            let window = handle(&args.window_handle)?;
            let previous = unsafe { GetForegroundWindow() };
            let minimized = unsafe { IsIconic(window).as_bool() };
            snap::recover(window, legacy)?;
            focus(window)?;
            Ok(
                json!({"windowHandle":hex(window),"previousForegroundWindow":hex(previous),
                "wasMinimized":minimized,"restored":minimized,"isForeground":true}),
            )
        }
        "WindowMoveCommand" => move_window(parse(args)?),
        "WindowCloseCommand" => {
            let args: WindowArgs = parse(args)?;
            let window = handle(&args.window_handle)?;
            let process = pid(window);
            unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) }
                .map_err(|error| os("WINDOW_CLOSE_FAILED", error))?;
            Ok(
                json!({"windowHandle":hex(window),"processId":process,"closeRequested":true,
                "closed":!unsafe { IsWindow(Some(window)).as_bool() }}),
            )
        }
        "ScreenScreenshotCommand" | "WindowScreenshotCommand" => screenshot(parse(args)?),
        "ScreenClickCommand" => click(parse(args)?),
        "WindowClickCommand"
        | "WindowDragCommand"
        | "ScreenDragCommand"
        | "ScreenMouseMoveCommand"
        | "ScreenScrollCommand" => input::execute(command, args, legacy),
        "UiTypeTextCommand" | "UiPressKeyCommand" => keyboard(command, parse(args)?, legacy),
        "ClipboardReadCommand" | "ClipboardWriteCommand" => {
            protected_clipboard::execute(command, args)
        }
        "ClipboardGetCommand" => {
            let args: ClipboardArgs = parse(args)?;
            let limit = within(
                args.max_characters.unwrap_or(65_536),
                1,
                65_536,
                "maxCharacters",
            )? as usize;
            let text = match clipboard()?.get_text() {
                Ok(text) => Some(text),
                Err(ClipboardError::ContentNotAvailable) => None,
                Err(error) => return Err(os("CLIPBOARD_READ_FAILED", error)),
            };
            let count = text.as_ref().map_or(0, |text| text.encode_utf16().count());
            let returned = text.as_ref().map(|text| truncate_utf16(text, limit));
            Ok(
                json!({"hasText":text.is_some(),"text":returned,"characterCount":count,"characterCountExact":true,
                "returnedCharacters":returned.map_or(0, |text| text.encode_utf16().count()),
                "truncated":count > limit}),
            )
        }
        "ClipboardSetCommand" => {
            let args: ClipboardArgs = parse(args)?;
            let text = args
                .text
                .ok_or_else(|| ToolError::invalid("Missing text"))?;
            let count = text.encode_utf16().count();
            if count > 65_536 || text.contains('\0') {
                return Err(ToolError::invalid(
                    "Clipboard text exceeds the limit or contains NUL",
                ));
            }
            let mut clipboard = clipboard()?;
            clipboard
                .set_text(text.as_str())
                .map_err(|error| os("CLIPBOARD_WRITE_FAILED", error))?;
            let verify = args.verify.unwrap_or(true);
            if verify
                && clipboard
                    .get_text()
                    .map_err(|error| os("CLIPBOARD_VERIFICATION_FAILED", error))?
                    != text
            {
                return Err(ToolError::new(
                    "CLIPBOARD_VERIFICATION_FAILED",
                    "Clipboard text changed",
                ));
            }
            Ok(json!({"characterCount":count,"verified":verify}))
        }
        "ProcessListCommand" => process_list(parse(args)?),
        "ProcessWaitCommand" | "WindowWaitCommand" => wait::execute(command, args),
        "ProcessKillCommand" | "AppCloseCommand" => process::execute(command, args),
        _ => Err(ToolError::new(
            "UNSUPPORTED_COMMAND",
            "Desktop command is unavailable",
        )),
    }
}

pub fn os(code: &'static str, error: impl std::fmt::Display) -> ToolError {
    ToolError::new(code, error.to_string())
}

pub fn handle(value: &str) -> ToolResult<HWND> {
    let window = parse_handle(value)?;
    if !unsafe { IsWindow(Some(window)).as_bool() } {
        return Err(ToolError::new(
            "WINDOW_NOT_FOUND",
            "Window handle does not exist",
        ));
    }
    Ok(window)
}

fn parse_handle(value: &str) -> ToolResult<HWND> {
    let value = value.trim();
    let parsed = if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        usize::from_str_radix(hex, 16)
    } else {
        value.parse()
    };
    let parsed = parsed.map_err(|_| ToolError::invalid("Invalid window handle"))?;
    if parsed == 0 {
        return Err(ToolError::invalid("Window handle must be nonzero"));
    }
    Ok(HWND(parsed as *mut c_void))
}

pub fn hex(window: HWND) -> String {
    format!("0x{:X}", window.0 as usize)
}

pub fn pid(window: HWND) -> u32 {
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    process
}

pub(crate) fn submit_file_dialog(window: HWND, expected_pid: u32) -> ToolResult<()> {
    require_foreground(window)?;
    if expected_pid == 0 || pid(window) != expected_pid {
        return Err(ToolError::new(
            "UI_FOREGROUND_MISMATCH",
            "Window process changed",
        ));
    }
    send_input(
        &[
            key_event(VK_RETURN.0, 0, KEYBD_EVENT_FLAGS(0)),
            key_event(VK_RETURN.0, 0, KEYEVENTF_KEYUP),
        ],
        "FILE_DIALOG_SUBMIT_FAILED",
    )
}

pub fn bounds(rect: RECT) -> Value {
    json!({"x":rect.left,"y":rect.top,"width":rect.right-rect.left,"height":rect.bottom-rect.top})
}

fn title(window: HWND) -> String {
    let mut text = [0u16; 2048];
    unsafe { GetWindowTextW(window, &mut text) };
    wide(&text)
}

pub fn wide(text: &[u16]) -> String {
    String::from_utf16_lossy(
        &text[..text
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(text.len())],
    )
}

pub(crate) fn rect(window: HWND) -> ToolResult<RECT> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(window, &mut rect) }.map_err(|error| os("WINDOW_NOT_FOUND", error))?;
    Ok(rect)
}

pub(crate) fn kill_process(args: Value) -> ToolResult {
    process::execute("ProcessKillCommand", args)
}

fn cloaked(window: HWND) -> bool {
    let mut cloaked = 0u32;
    unsafe {
        let _ = DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        );
    }
    cloaked != 0
}

pub fn require_foreground(window: HWND) -> ToolResult<()> {
    if unsafe { GetForegroundWindow() } == window {
        Ok(())
    } else {
        Err(ToolError::new(
            "UI_FOREGROUND_MISMATCH",
            "Expected window is not in the foreground",
        ))
    }
}

pub fn focus(window: HWND) -> ToolResult<()> {
    let failure = || {
        ToolError::new(
            "WINDOW_FOCUS_FAILED",
            "Windows did not grant foreground access",
        )
    };
    let identity = window_identity(window)?;
    shell::require_input_desktop(&[window])?;
    if unsafe { GetAncestor(window, GA_ROOT) } != window
        || !unsafe { IsWindowVisible(window).as_bool() && IsWindowEnabled(window).as_bool() }
        || cloaked(window)
    {
        return Err(failure());
    }
    let previous = unsafe { GetForegroundWindow() };
    if unsafe { IsIconic(window).as_bool() } {
        let _ = unsafe { ShowWindowAsync(window, SW_RESTORE) };
        if !wait_until(Duration::from_millis(800), || {
            window_identity(window).ok() == Some(identity) && !unsafe { IsIconic(window).as_bool() }
        }) {
            return Err(failure());
        }
    }
    let unchanged = || window_identity(window).ok() == Some(identity);
    let foreground = || unchanged() && require_foreground(window).is_ok();
    if foreground() {
        return Ok(());
    }
    let current = unsafe { GetForegroundWindow() };
    if !unchanged() || current != previous {
        return Err(failure());
    }
    let _ = unsafe { SetForegroundWindow(window) };
    if wait_until(Duration::from_millis(300), foreground) {
        return Ok(());
    }
    // Do not take focus back after it moved to a different window while waiting.
    shell::require_input_desktop(&[window])?;
    if unchanged() && unsafe { GetForegroundWindow() } == current {
        let _ = uia::request_window_focus(window);
        if wait_until(Duration::from_millis(400), foreground) {
            return Ok(());
        }
    }
    if unchanged()
        && request_foreground_via_input_queue(window, identity, current)?
        && wait_until(Duration::from_millis(500), foreground)
    {
        return Ok(());
    }
    Err(failure())
}

struct InputQueueAttachment {
    caller: u32,
    peer: u32,
}

impl Drop for InputQueueAttachment {
    fn drop(&mut self) {
        let _ = unsafe { AttachThreadInput(self.caller, self.peer, false) };
    }
}

fn request_foreground_via_input_queue(
    window: HWND,
    identity: (u32, u32),
    previous: HWND,
) -> ToolResult<bool> {
    let Ok(source) = window_identity(previous) else {
        return Ok(false);
    };
    let caller = unsafe { GetCurrentThreadId() };
    if source.0 == caller
        || window_identity(window).ok() != Some(identity)
        || unsafe { GetForegroundWindow() } != previous
    {
        return Ok(false);
    }
    shell::require_input_desktop(&[previous, window])?;
    // Do not attach to an unresponsive queue. WM_NULL leaves both windows unchanged.
    for hwnd in [previous, window] {
        let responded = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
                100,
                None,
            )
        };
        if responded.0 == 0 {
            return Ok(false);
        }
    }
    let same_windows = || {
        window_identity(previous).ok() == Some(source)
            && window_identity(window).ok() == Some(identity)
            && unsafe { GetForegroundWindow() } == previous
    };
    // Tokio's blocking worker may never have created a Win32 message queue.
    let _ = unsafe { PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE) };
    let idle = |thread| {
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let busy = GUI_INMENUMODE | GUI_INMOVESIZE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE;
        unsafe { GetGUIThreadInfo(thread, &mut info) }.is_ok()
            && (info.flags & busy).0 == 0
            && info.hwndCapture.is_invalid()
    };
    let eligible = || {
        same_windows()
            && unsafe { IsWindowVisible(window).as_bool() && IsWindowEnabled(window).as_bool() }
            && unsafe { GetAncestor(window, GA_ROOT) } == window
            && unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32 & WS_EX_NOACTIVATE.0 == 0
    };
    // Attaching queues resets keyboard state. Avoid both busy UI threads.
    if !idle(source.0)
        || !idle(identity.0)
        || !eligible()
        || cloaked(window)
        || (1..=254).any(|key| unsafe { GetAsyncKeyState(key) } < 0)
    {
        return Ok(false);
    }
    let attach = |peer| {
        unsafe { AttachThreadInput(caller, peer, true) }
            .as_bool()
            .then(|| InputQueueAttachment { caller, peer })
    };
    let Some(source_link) = attach(source.0) else {
        return Ok(false);
    };
    // A popup can already be active on its own background queue. Joining
    // only the foreground queue still leaves activation across queues.
    let target_link = if identity.0 != caller && identity.0 != source.0 {
        if !same_windows() {
            return Ok(false);
        }
        let Some(link) = attach(identity.0) else {
            return Ok(false);
        };
        Some(link)
    } else {
        None
    };
    let issued = eligible();
    if issued {
        let _ = unsafe { SetForegroundWindow(window) };
    }
    // Detach in reverse order before waiting, UI Automation or any input.
    drop(target_link);
    drop(source_link);
    Ok(issued)
}

fn window_identity(window: HWND) -> ToolResult<(u32, u32)> {
    let mut process = 0;
    let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    if thread == 0 || process == 0 {
        return Err(ToolError::new(
            "WINDOW_NOT_FOUND",
            "Window no longer exists",
        ));
    }
    Ok((thread, process))
}

fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let start = std::time::Instant::now();
    loop {
        if condition() {
            return true;
        }
        let elapsed = start.elapsed();
        if elapsed >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25).min(timeout - elapsed));
    }
}

fn windows() -> ToolResult<Vec<HWND>> {
    unsafe extern "system" fn collect(window: HWND, data: LPARAM) -> BOOL {
        unsafe { &mut *(data.0 as *mut Vec<HWND>) }.push(window);
        BOOL(1)
    }
    let mut windows = Vec::new();
    unsafe {
        EnumWindows(
            Some(collect),
            LPARAM((&mut windows as *mut Vec<HWND>) as isize),
        )
    }
    .map_err(|error| os("WINDOW_ENUMERATION_FAILED", error))?;
    Ok(windows)
}

pub(crate) fn processes() -> ToolResult<std::collections::HashMap<u32, String>> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
        .map_err(|error| os("INTERNAL_ERROR", error))?;
    let mut data = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut entries = std::collections::HashMap::new();
    if unsafe { Process32FirstW(snapshot, &mut data) }.is_ok() {
        loop {
            let name = wide(&data.szExeFile);
            entries.insert(
                data.th32ProcessID,
                name.strip_suffix(".exe").unwrap_or(&name).to_owned(),
            );
            if unsafe { Process32NextW(snapshot, &mut data) }.is_err() {
                break;
            }
        }
    }
    let _ = unsafe { CloseHandle(snapshot) };
    Ok(entries)
}

pub(crate) fn window_list(args: WindowList) -> ToolResult {
    let max = within(args.max_windows.unwrap_or(100), 1, 1000, "maxWindows")? as usize;
    let foreground = unsafe { GetForegroundWindow() };
    let processes = processes()?;
    let mut entries = Vec::new();
    let mut truncated = false;
    let query = args
        .title_contains
        .as_deref()
        .unwrap_or_default()
        .to_lowercase();
    let offset = args.offset.unwrap_or_default();
    let mut skip = offset;
    let mut listed = windows()?;
    // Modern Shell hosts can be omitted by EnumWindows even when visible.
    // Their thread windows are filtered by the same class and image checks.
    let mut seen: std::collections::HashSet<_> =
        listed.iter().map(|window| window.0 as usize).collect();
    for window in std::iter::once(foreground).chain(shell::host_windows(&processes)) {
        if !window.is_invalid()
            && seen.insert(window.0 as usize)
            && shell::surface(&shell::class(window), pid(window)).is_some()
        {
            listed.push(window);
        }
    }
    for (z, window) in listed.into_iter().enumerate() {
        let visible = unsafe { IsWindowVisible(window).as_bool() };
        let cloaked = cloaked(window);
        if !args.include_invisible && (!visible || cloaked) {
            continue;
        }
        let title = title(window);
        let pid = pid(window);
        let process = processes.get(&pid).map_or("", String::as_str);
        if (!query.is_empty() && !title.to_lowercase().contains(&query))
            || args
                .process_name
                .as_ref()
                .is_some_and(|name| !process.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let class = shell::class(window);
        let shell_surface = (visible && !cloaked)
            .then(|| shell::surface(&class, pid))
            .flatten();
        if !args.include_untitled && title.is_empty() && shell_surface.is_none() {
            continue;
        }
        let Ok(rect) = rect(window) else { continue };
        if skip > 0 {
            skip -= 1;
            continue;
        }
        if entries.len() == max {
            truncated = true;
            break;
        }
        let mut entry = json!({"windowHandle":hex(window),"windowHandleDecimal":(window.0 as usize).to_string(),
            "title":title,"processId":pid,"processName":processes.get(&pid).map_or("",String::as_str),
            "className":class,"bounds":bounds(rect),"isVisible":visible,
            "isEnabled":unsafe { IsWindowEnabled(window).as_bool() },
            "isCloaked":cloaked,"isMinimized":unsafe { IsIconic(window).as_bool() },
            "isMaximized":unsafe { IsZoomed(window).as_bool() },"isForeground":window == foreground,"zOrder":z});
        if let Some(surface) = shell_surface {
            entry["shellSurface"] = json!(if surface == shell::Surface::ExplorerFlyout
                && snap::active(window)
            {
                "snapLayout"
            } else {
                surface.name()
            });
        }
        if args.compact {
            entry
                .as_object_mut()
                .unwrap()
                .retain(|k, v| match k.as_str() {
                    "windowHandleDecimal" => false,
                    "isVisible" | "isEnabled" => v != true,
                    "isMinimized" | "isMaximized" | "isCloaked" => v != false,
                    _ => true,
                });
        }
        entries.push(entry);
    }
    let mut result =
        json!({"windows":entries,"count":entries.len(),"maxWindows":max,"truncated":truncated});
    if (args.compact
        || args.offset.is_some()
        || args.title_contains.is_some()
        || args.process_name.is_some())
        && truncated
    {
        result["nextOffset"] = json!(offset + entries.len());
    }
    Ok(result)
}

fn process_list(args: ProcessList) -> ToolResult {
    let limit = within(args.max_results.unwrap_or(200), 1, 1000, "maxResults")? as usize;
    let query = args.name_contains.unwrap_or_default().to_lowercase();
    let mut by_process = std::collections::HashMap::new();
    for window in windows()? {
        if unsafe { IsWindowVisible(window).as_bool() } && !cloaked(window) {
            let title = title(window);
            if !title.is_empty() {
                by_process
                    .entry(pid(window))
                    .or_insert((hex(window), title));
            }
        }
    }
    let mut list: Vec<_> = processes()?
        .into_iter()
        .filter(|(pid, name)| {
            (args.include_windowless.unwrap_or(true) || by_process.contains_key(pid))
                && name.to_lowercase().contains(&query)
        })
        .collect();
    list.sort_unstable_by_key(|(pid, _)| *pid);
    let offset = args.offset.unwrap_or_default();
    let list = list.get(offset..).unwrap_or_default();
    let truncated = list.len() > limit;
    let list = &list[..limit.min(list.len())];
    let entries: Vec<_> = list.iter().map(|(pid, name)| {
        let window = by_process.get(pid);
        let mut session = 0;
        let known = unsafe { ProcessIdToSessionId(*pid, &mut session).is_ok() };
        json!({"processId":pid,"processName":name,"sessionId":known.then_some(session),
            "mainWindowHandle":window.map(|(handle,_)|handle),"mainWindowTitle":window.map(|(_,title)|title)})
    }).collect();
    let mut result = json!({"count":entries.len(),"truncated":truncated,"processes":entries});
    if args.compact {
        for row in result["processes"].as_array_mut().unwrap() {
            row.as_object_mut().unwrap().retain(|_, v| !v.is_null());
        }
    }
    if truncated && (args.compact || args.offset.is_some()) {
        result["nextOffset"] = json!(offset + entries.len());
    }
    Ok(result)
}

pub(crate) fn guard_pid(window: HWND, expected: Option<u32>) -> ToolResult<()> {
    if expected.is_some_and(|id| id == 0 || id != pid(window)) {
        return Err(ToolError::new(
            "WINDOW_GUARD_MISMATCH",
            "Window PID changed",
        ));
    }
    Ok(())
}

fn move_window(args: MoveWindow) -> ToolResult {
    let window = handle(&args.window_handle)?;
    guard_pid(window, args.expected_process_id)?;
    let w = within(args.width, 1, 100_000, "width")?;
    let h = within(args.height, 1, 100_000, "height")?;
    let x = within(args.x, -100_000, 100_000, "x")?;
    let y = within(args.y, -100_000, 100_000, "y")?;
    let minimized = unsafe { IsIconic(window).as_bool() };
    let maximized = unsafe { IsZoomed(window).as_bool() };
    let restore = (minimized || maximized) && args.restore_if_needed.unwrap_or(true);
    let identity = window_identity(window)?;
    shell::require_input_desktop(&[window])?;
    let mut settled = 0;
    let normal = || !unsafe { IsIconic(window).as_bool() || IsZoomed(window).as_bool() };
    if restore {
        let _ = unsafe { ShowWindowAsync(window, SW_RESTORE) };
        if !wait_until(Duration::from_millis(800), || {
            settled = if window_identity(window).ok() == Some(identity) && normal() {
                settled + 1
            } else {
                0
            };
            settled >= 3
        }) {
            return Err(ToolError::new(
                "WINDOW_MOVE_FAILED",
                "The window did not finish restoring before move",
            ));
        }
    }
    if !normal() || window_identity(window)? != identity {
        return Err(ToolError::new(
            "WINDOW_MOVE_FAILED",
            "The requested window is no longer in a movable state",
        ));
    }
    shell::require_input_desktop(&[window])?;
    unsafe {
        SetWindowPos(
            window,
            None,
            x,
            y,
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        )
    }
    .map_err(|error| os("WINDOW_MOVE_FAILED", error))?;
    let requested = RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    };
    let mut observed = None;
    settled = 0;
    if !wait_until(Duration::from_millis(800), || {
        observed = (window_identity(window).ok() == Some(identity) && normal())
            .then(|| rect(window).ok())
            .flatten();
        settled = if observed == Some(requested) {
            settled + 1
        } else {
            0
        };
        settled >= 3
    }) {
        return Err(ToolError::new(
            "WINDOW_MOVE_FAILED",
            format!(
                "The first move did not settle at the requested bounds. Observed: {}",
                observed.map_or(Value::Null, bounds),
            ),
        ));
    }
    Ok(
        json!({"windowHandle":hex(window),"wasMinimized":minimized,"wasMaximized":maximized,
        "restored":restore,"bounds":bounds(observed.expect("verified rectangle"))}),
    )
}

#[derive(Clone, Copy)]
struct Monitor {
    area: RECT,
    work: RECT,
    name: [u16; 32],
    primary: bool,
    dpi_x: u32,
    dpi_y: u32,
}

fn monitors() -> ToolResult<Vec<Monitor>> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool() } {
            let (mut x, mut y) = (96, 96);
            let _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) };
            unsafe { &mut *(data.0 as *mut Vec<Monitor>) }.push(Monitor {
                area: info.monitorInfo.rcMonitor,
                work: info.monitorInfo.rcWork,
                name: info.szDevice,
                primary: info.monitorInfo.dwFlags & 1 != 0,
                dpi_x: x,
                dpi_y: y,
            });
        }
        BOOL(1)
    }
    let mut monitors: Vec<Monitor> = Vec::new();
    if !unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM((&mut monitors as *mut Vec<Monitor>) as isize),
        )
        .as_bool()
    } || monitors.is_empty()
    {
        return Err(ToolError::new(
            "SCREEN_SCREENSHOT_FAILED",
            "No interactive monitors available",
        ));
    }
    monitors.sort_by_key(|monitor| {
        (
            !monitor.primary,
            monitor.area.left,
            monitor.area.top,
            monitor.name,
        )
    });
    Ok(monitors)
}

fn virtual_screen(monitors: &[Monitor]) -> RECT {
    monitors
        .iter()
        .skip(1)
        .fold(monitors[0].area, |all, monitor| RECT {
            left: all.left.min(monitor.area.left),
            top: all.top.min(monitor.area.top),
            right: all.right.max(monitor.area.right),
            bottom: all.bottom.max(monitor.area.bottom),
        })
}

fn contains(area: RECT, x: i32, y: i32) -> bool {
    x >= area.left && x < area.right && y >= area.top && y < area.bottom
}

fn intersection(a: RECT, b: RECT) -> Option<RECT> {
    let rect = RECT {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    };
    (rect.left < rect.right && rect.top < rect.bottom).then_some(rect)
}

fn window_crop(window: RECT, visible: RECT, args: &Screenshot) -> ToolResult<RECT> {
    let bad = || ToolError::invalid("Use x,y,width,height inside the visible window rectangle");
    match (args.x, args.y, args.width, args.height) {
        (None, None, None, None) => Ok(visible),
        (Some(x), Some(y), Some(w), Some(h)) if x >= 0 && y >= 0 && w > 0 && h > 0 => {
            let left = window.left.checked_add(x).ok_or_else(bad)?;
            let top = window.top.checked_add(y).ok_or_else(bad)?;
            let r = RECT {
                left,
                top,
                right: left.checked_add(w).ok_or_else(bad)?,
                bottom: top.checked_add(h).ok_or_else(bad)?,
            };
            if intersection(r, visible) != Some(r) {
                return Err(bad());
            }
            Ok(r)
        }
        _ => Err(bad()),
    }
}

fn window_only_guard(hwnd: HWND, expected: Option<u32>) -> ToolResult<()> {
    if expected.is_none() {
        return Err(ToolError::invalid("windowOnly requires expectedProcessId"));
    }
    guard_pid(hwnd, expected)?;
    shell::require_input_desktop(&[hwnd])?;
    require_foreground(hwnd)?;
    let mut affinity = 0;
    if unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) }.is_err() || affinity != 0 {
        return Err(ToolError::new(
            "WINDOW_CAPTURE_PROTECTED",
            "Window capture not permitted",
        ));
    }
    Ok(())
}
fn screenshot(args: Screenshot) -> ToolResult {
    let compare =
        args.compact || args.if_frame_hash.is_some() || args.diff || args.previous_tiles.is_some();
    if args
        .previous_tiles
        .as_ref()
        .is_some_and(|t| t.len() > 832 || !t.is_ascii())
        || args
            .ocr
            .as_deref()
            .is_some_and(|m| !matches!(m, "only" | "both"))
        || (args.ocr.as_deref() == Some("only") && (args.diff || args.previous_tiles.is_some()))
    {
        return Err(ToolError::invalid(
            "Use OCR only/both; diff requires image output and previousTiles from that image",
        ));
    }
    if args.if_frame_hash.as_ref().is_some_and(|v| {
        v.len() != 64
            || !v
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    }) {
        return Err(ToolError::invalid(
            "ifFrameHash must be a lowercase SHA-256 frameHash",
        ));
    }
    let monitors = monitors()?;
    let screen = virtual_screen(&monitors);
    let window = args.window_handle.as_deref().map(handle).transpose()?;
    #[cfg(feature = "dev-live-preview")]
    let check_preview = || -> ToolResult<()> {
        if let Some(process) = args.preview_pid {
            let target = window.ok_or_else(|| ToolError::invalid("Missing preview window"))?;
            shell::require_input_desktop(&[target])?;
            require_foreground(target)?;
            if process == 0 || pid(target) != process {
                return Err(ToolError::new("WINDOW_GUARD_MISMATCH", "Window changed"));
            }
        }
        Ok(())
    };
    #[cfg(feature = "dev-live-preview")]
    check_preview()?;
    let max_w = within(
        args.max_width
            .unwrap_or(if window.is_some() { 1920 } else { 4096 }),
        1,
        4096,
        "maxWidth",
    )?;
    let max_h = within(
        args.max_height
            .unwrap_or(if window.is_some() { 1080 } else { 4096 }),
        1,
        4096,
        "maxHeight",
    )?;
    let mut original = None;
    let (mode, area) = if let Some(window) = window {
        guard_pid(window, args.expected_process_id)?;
        if unsafe { IsIconic(window).as_bool() || !IsWindowVisible(window).as_bool() }
            || cloaked(window)
        {
            return Err(ToolError::new(
                "WINDOW_SCREENSHOT_FAILED",
                "Window is minimized, hidden, or cloaked",
            ));
        }
        let outer = rect(window)?;
        if compare || args.x.is_some() || args.expected_process_id.is_some() {
            original = Some((window_identity(window)?, outer));
        }
        let area = intersection(outer, screen).ok_or_else(|| {
            ToolError::new(
                "WINDOW_SCREENSHOT_FAILED",
                "Window is outside the virtual screen",
            )
        })?;
        ("window", window_crop(outer, area, &args)?)
    } else if let Some(index) = args.monitor_index {
        if [args.x, args.y, args.width, args.height]
            .iter()
            .any(Option::is_some)
        {
            return Err(ToolError::invalid("Use monitorIndex or a region"));
        }
        let monitor = monitors
            .get(index as usize)
            .ok_or_else(|| ToolError::invalid("Unknown monitorIndex"))?;
        ("monitor", monitor.area)
    } else {
        match (args.x, args.y, args.width, args.height) {
            (None, None, None, None) => ("virtualScreen", screen),
            (Some(x), Some(y), Some(w), Some(h)) if w > 0 && h > 0 => {
                let region = RECT {
                    left: x,
                    top: y,
                    right: x.saturating_add(w),
                    bottom: y.saturating_add(h),
                };
                if intersection(region, screen) != Some(region) {
                    return Err(ToolError::new(
                        "SCREEN_POINT_OUT_OF_BOUNDS",
                        "Region must be inside the virtual screen",
                    ));
                }
                ("region", region)
            }
            _ => {
                return Err(ToolError::invalid(
                    "A region requires x, y, width, and height",
                ));
            }
        }
    };
    let (source, dc) = if args.window_only {
        let hwnd = window.ok_or_else(|| ToolError::invalid("windowOnly requires windowHandle"))?;
        window_only_guard(hwnd, args.expected_process_id)?;
        let outer = original
            .ok_or_else(|| ToolError::invalid("Missing identity"))?
            .1;
        (
            RECT {
                left: area.left - outer.left,
                top: area.top - outer.top,
                right: area.right - outer.left,
                bottom: area.bottom - outer.top,
            },
            Some(hwnd),
        )
    } else {
        (area, None)
    };
    let original_w = area.right - area.left;
    let original_h = area.bottom - area.top;
    let scale = 1.0_f64
        .min(f64::from(max_w) / f64::from(original_w))
        .min(f64::from(max_h) / f64::from(original_h))
        .min((4_000_000.0 / (f64::from(original_w) * f64::from(original_h))).sqrt());
    let w = ((f64::from(original_w) * scale).floor() as i32).max(1);
    let h = ((f64::from(original_h) * scale).floor() as i32).max(1);
    let mut result = json!({"bounds":bounds(area),"originalWidth":original_w,"originalHeight":original_h,
        "width":w,"height":h,"scaled":w != original_w || h != original_h,"captureMethod":"ScreenBitBlt"});
    if dc.is_some() {
        result["captureMethod"] = json!("WindowDC");
    }
    let png = if compare || dc.is_some() {
        let context = json!([
            mode,
            args.monitor_index,
            window.map(hex),
            original.map(|(identity, r)| (identity, bounds(r))),
            bounds(area),
            w,
            h,
            args.window_only,
            args.grayscale,
            args.ocr,
            args.diff || args.previous_tiles.is_some()
        ]);
        let (hash, png) = conditional_png(source, dc, w, h, &context, &args, &mut result)?;
        if compare {
            result["unchanged"] = json!(args.if_frame_hash.as_ref() == Some(&hash));
            result["frameHash"] = json!(hash);
        }
        png
    } else if args.grayscale || args.ocr.is_some() {
        let rgb = capture_rgb(source, w, h, None)?;
        output::render(rgb, w, h, &args, &Value::Null, &mut result)?
    } else {
        Some(capture_png(area, w, h)?)
    };
    if let Some(hwnd) = dc {
        window_only_guard(hwnd, args.expected_process_id)?;
    }
    if let (Some(window), Some((identity, outer))) = (window, original) {
        if window_identity(window)? != identity
            || rect(window)? != outer
            || unsafe { IsIconic(window).as_bool() || !IsWindowVisible(window).as_bool() }
            || cloaked(window)
        {
            return Err(ToolError::new(
                "WINDOW_GUARD_MISMATCH",
                "Window changed during capture",
            ));
        }
    }
    #[cfg(feature = "dev-live-preview")]
    if args.preview_pid.is_some() {
        check_preview()?;
        if intersection(rect(window.unwrap())?, screen) != Some(area) {
            return Err(ToolError::new("WINDOW_GUARD_MISMATCH", "Window moved"));
        }
    }
    if let Some(png) = png {
        if png.len() > 6 * 1024 * 1024 {
            return Err(ToolError::new(
                "SCREEN_SCREENSHOT_TOO_LARGE",
                "Lower maxWidth or maxHeight",
            ));
        }
        result["mimeType"] = json!("image/png");
        result["byteLength"] = json!(png.len());
        result["sha256"] = json!(sha256(&png));
        result["pngBase64"] = Value::String(STANDARD.encode(png));
    }
    if let Some(window) = window {
        let pid = pid(window);
        result["windowHandle"] = json!(hex(window));
        result["title"] = json!(title(window));
        result["processId"] = json!(pid);
        result["processName"] = json!(processes()?.get(&pid).map_or("", String::as_str));
        if !args.compact {
            result["wasMinimized"] = json!(false);
        }
    } else {
        result["captureMode"] = json!(mode);
        if args.compact {
            if let Some(i) = args.monitor_index {
                result["selectedMonitorIndex"] = json!(i);
            }
            return Ok(result);
        }
        result["selectedMonitorIndex"] = json!(args.monitor_index);
        result["virtualScreenBounds"] = bounds(screen);
        result["monitors"] = json!(monitors.iter().enumerate().map(|(index, m)| json!({
            "index":index,"deviceName":wide(&m.name),"isPrimary":m.primary,"bounds":bounds(m.area),
            "workArea":bounds(m.work),"dpiX":m.dpi_x,"dpiY":m.dpi_y,"scaleFactor":f64::from(m.dpi_x)/96.0
        })).collect::<Vec<_>>());
    }
    Ok(result)
}

fn capture_png(area: RECT, width: i32, height: i32) -> ToolResult<Vec<u8>> {
    encode_png(&capture_rgb(area, width, height, None)?, width, height)
}

fn capture_rgb(area: RECT, width: i32, height: i32, window: Option<HWND>) -> ToolResult<Vec<u8>> {
    capture_surface(area, width, height, window, false)
}

fn capture_surface(
    area: RECT,
    width: i32,
    height: i32,
    window: Option<HWND>,
    render: bool,
) -> ToolResult<Vec<u8>> {
    with_surface(area, width, height, window, render, None, |pixels, _| {
        Ok(to_rgb(pixels))
    })
}

fn to_rgb(pixels: &[u8]) -> Vec<u8> {
    let mut rgb = vec![0; pixels.len() / 4 * 3];
    bgra_to_rgb(pixels, &mut rgb);
    rgb
}

fn frame_hash(context: &Value, pixels: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(context.to_string());
    hash.update(pixels);
    format!("{:x}", hash.finalize())
}

// Hash the native bitmap before scaling or PNG encoding. Resample that same
// bitmap (not a second desktop read), so the validator describes the returned frame.
#[cfg(test)]
#[test]
fn compact_native_pixel_and_region_guards() {
    let mut pixels = vec![0u8; 128 * 64 * 4];
    let context = json!([0, 0, 128, 64, 8, 4]);
    let first = frame_hash(&context, &pixels);
    assert_ne!(first, frame_hash(&json!([1, 0, 128, 64, 8, 4]), &pixels));
    let i = pixels.len() - 2;
    pixels[i] = 1;
    assert_ne!(first, frame_hash(&context, &pixels));
    let outer = RECT {
        left: -15,
        top: 20,
        right: 100,
        bottom: 220,
    };
    let visible = RECT { left: 0, ..outer };
    for val in [
        json!({"x":0,"y":1,"width":5,"height":5}),
        json!({"x":10}),
        json!({"x":16,"y":1,"width":2147483647,"height":10}),
    ] {
        assert!(window_crop(outer, visible, &parse(val).unwrap()).is_err());
    }
    let result = window_crop(
        outer,
        visible,
        &parse(json!({"x":15,"y":2,"width":8,"height":20})).unwrap(),
    )
    .unwrap();
    assert_eq!(bounds(result), json!({"x":0,"y":22,"width":8,"height":20}));
}

fn conditional_png(
    area: RECT,
    dc: Option<HWND>,
    w: i32,
    h: i32,
    context: &Value,
    args: &Screenshot,
    result: &mut Value,
) -> ToolResult<(String, Option<Vec<u8>>)> {
    let (sw, sh) = (area.right - area.left, area.bottom - area.top);
    if i64::from(sw) * i64::from(sh) > 16_000_000 {
        return Err(ToolError::invalid(
            "Frame comparison requires a region up to 16M native pixels",
        ));
    }
    with_surface(area, sw, sh, dc, false, None, |pixels, info| {
        let fallback;
        let pixels = if let Some(hwnd) = dc
            && pixels.chunks_exact(4).all(|c| c[..3] == [0, 0, 0])
        {
            window_only_guard(hwnd, args.expected_process_id)?;
            fallback = feedback::compositor_crop(hwnd, area)?;
            result["captureMethod"] = json!("PrintWindow");
            fallback.as_slice()
        } else {
            pixels
        };
        let hash = if args.compact
            || args.diff
            || args.if_frame_hash.is_some()
            || args.previous_tiles.is_some()
        {
            frame_hash(context, pixels)
        } else {
            String::new()
        };
        if args.if_frame_hash.as_deref() == Some(hash.as_str()) {
            return Ok((hash, None));
        }
        let rgb = if (sw, sh) == (w, h) {
            to_rgb(pixels)
        } else {
            with_surface(area, w, h, None, false, Some((pixels, info)), |small, _| {
                Ok(to_rgb(small))
            })?
        };
        Ok((hash, output::render(rgb, w, h, args, context, result)?))
    })
}

fn with_surface<T>(
    area: RECT,
    width: i32,
    height: i32,
    window: Option<HWND>,
    render: bool,
    source: Option<(&[u8], &BITMAPINFO)>,
    consume: impl FnOnce(&[u8], &BITMAPINFO) -> ToolResult<T>,
) -> ToolResult<T> {
    const CODE: &str = "SCREEN_SCREENSHOT_FAILED";
    struct Screen(HDC, Option<HWND>);
    impl Drop for Screen {
        fn drop(&mut self) {
            unsafe {
                ReleaseDC(self.1, self.0);
            }
        }
    }
    struct Memory(HDC);
    impl Drop for Memory {
        fn drop(&mut self) {
            let _ = unsafe { DeleteDC(self.0) };
        }
    }
    struct Bitmap(HBITMAP);
    impl Drop for Bitmap {
        fn drop(&mut self) {
            let _ = unsafe { DeleteObject(self.0.into()) };
        }
    }

    let screen = Screen(
        unsafe {
            if window.is_some() {
                GetWindowDC(window)
            } else {
                GetDC(None)
            }
        },
        window,
    );
    if screen.0.is_invalid() {
        return Err(ToolError::new(CODE, "Cannot open screen device context"));
    }
    let memory = Memory(unsafe { CreateCompatibleDC(Some(screen.0)) });
    if memory.0.is_invalid() {
        return Err(ToolError::new(CODE, "Cannot create capture device context"));
    }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let bitmap = Bitmap(
        unsafe { CreateDIBSection(Some(screen.0), &info, DIB_RGB_COLORS, &mut bits, None, 0) }
            .map_err(|error| os(CODE, error))?,
    );
    if bits.is_null() {
        return Err(ToolError::new(CODE, "Screen capture buffer is unavailable"));
    }
    let bitmap_pixels = unsafe {
        let previous = SelectObject(memory.0, bitmap.0.into());
        if previous.is_invalid() {
            return Err(ToolError::new(CODE, "Cannot select capture bitmap"));
        }
        let _ = SetStretchBltMode(memory.0, HALFTONE);
        let copied = if let Some((data, src)) = source {
            StretchDIBits(
                memory.0,
                0,
                0,
                width,
                height,
                0,
                0,
                src.bmiHeader.biWidth,
                -src.bmiHeader.biHeight,
                Some(data.as_ptr().cast()),
                src,
                DIB_RGB_COLORS,
                SRCCOPY,
            ) > 0
        } else if render {
            #[link(name = "user32")]
            unsafe extern "system" {
                fn PrintWindow(hwnd: HWND, dc: HDC, flags: u32) -> BOOL;
            }
            PrintWindow(
                window.expect("window render"),
                memory.0,
                PW_RENDERFULLCONTENT,
            )
            .as_bool()
        } else if width == area.right - area.left && height == area.bottom - area.top {
            BitBlt(
                memory.0,
                0,
                0,
                width,
                height,
                Some(screen.0),
                area.left,
                area.top,
                if window.is_some() {
                    SRCCOPY
                } else {
                    SRCCOPY | CAPTUREBLT
                },
            )
            .is_ok()
        } else {
            StretchBlt(
                memory.0,
                0,
                0,
                width,
                height,
                Some(screen.0),
                area.left,
                area.top,
                area.right - area.left,
                area.bottom - area.top,
                if window.is_some() {
                    SRCCOPY
                } else {
                    SRCCOPY | CAPTUREBLT
                },
            )
            .as_bool()
        };
        let _ = SelectObject(memory.0, previous);
        if !copied || !GdiFlush().as_bool() {
            return Err(ToolError::new(CODE, "Windows could not copy screen pixels"));
        }
        std::slice::from_raw_parts(bits.cast::<u8>(), (width * height * 4) as usize)
    };
    consume(bitmap_pixels, &info)
}

fn bgra_to_rgb(src: &[u8], dst: &mut [u8]) {
    for (out, pixel) in dst
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<4>().0)
    {
        *out = [pixel[2], pixel[1], pixel[0]];
    }
}

fn encode_png(rgb: &[u8], width: i32, height: i32) -> ToolResult<Vec<u8>> {
    const CODE: &str = "SCREEN_SCREENSHOT_FAILED";
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, width as u32, height as u32);
    encoder.set_color(png::ColorType::Rgb);
    // Avoid an adaptive filter search on the latency-sensitive bounded frames.
    if width <= 1280 && height <= 900 {
        encoder.set_compression(png::Compression::Fast);
        encoder.set_filter(png::Filter::Up);
    }
    let mut writer = encoder.write_header().map_err(|error| os(CODE, error))?;
    writer
        .write_image_data(rgb)
        .map_err(|error| os(CODE, error))?;
    writer.finish().map_err(|error| os(CODE, error))?;
    Ok(png)
}

fn click(args: Click) -> ToolResult {
    let foreground = handle(&args.expected_foreground_window_handle)?;
    let window = args
        .expected_hit_window_handle
        .as_deref()
        .map(handle)
        .transpose()?
        .unwrap_or(foreground);
    let separate = window != foreground;
    let button = args
        .button
        .as_deref()
        .unwrap_or("left")
        .to_ascii_lowercase();
    let (down, up) = match button.as_str() {
        "left" => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        _ => return Err(ToolError::invalid("button must be left, right, or middle")),
    };
    let count = within(args.click_count.unwrap_or(1), 1, 3, "clickCount")?;
    let monitors = monitors()?;
    let index = monitors
        .iter()
        .position(|monitor| contains(monitor.area, args.x, args.y))
        .ok_or_else(|| {
            ToolError::new(
                "SCREEN_POINT_OUT_OF_BOUNDS",
                "Point is outside the physical monitors",
            )
        })?;
    if args
        .monitor_index
        .is_some_and(|requested| requested != index as i32)
    {
        return Err(ToolError::new(
            "SCREEN_MONITOR_MISMATCH",
            "Point is outside the requested monitor",
        ));
    }
    let process = pid(window);
    let foreground_process = pid(foreground);
    let name = title(window);
    let shell_surface = if separate {
        if args.expected_process_id != Some(process) || count != 1 {
            return Err(ToolError::invalid(
                "A separate Shell target requires its process ID and a single click",
            ));
        }
        Some(
            shell::surface(&shell::class(window), process)
                .filter(|s| *s != shell::Surface::ExplorerFlyout)
                .ok_or_else(|| {
                    ToolError::new(
                        "SCREEN_HIT_TARGET_MISMATCH",
                        "A separate target must be a Windows Start Menu or taskbar surface",
                    )
                })?,
        )
    } else {
        None
    };
    let point = POINT {
        x: args.x,
        y: args.y,
    };
    let guard = || -> ToolResult<HWND> {
        shell::require_input_desktop(&[foreground, window])?;
        if unsafe { GetForegroundWindow() } != foreground
            || pid(foreground) != foreground_process
            || pid(window) != process
            || args
                .expected_process_id
                .is_some_and(|expected| expected != process)
            || args
                .expected_window_title
                .as_ref()
                .is_some_and(|expected| expected != &title(window))
        {
            return Err(ToolError::new(
                "SCREEN_FOREGROUND_MISMATCH",
                "Foreground window guard failed",
            ));
        }
        let hit = unsafe { WindowFromPoint(point) };
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        unsafe { GetGUIThreadInfo(0, &mut gui) }
            .map_err(|error| os("SCREEN_FOREGROUND_MISMATCH", error))?;
        if !contains(rect(window)?, point.x, point.y)
            || unsafe { GetAncestor(hit, GA_ROOT) } != window
            || !gui.hwndCapture.is_invalid()
                && unsafe { GetAncestor(gui.hwndCapture, GA_ROOT) } != window
            || separate && (!unsafe { IsWindowVisible(window) }.as_bool() || cloaked(window))
        {
            return Err(ToolError::new(
                "SCREEN_HIT_TARGET_MISMATCH",
                "Point does not hit the expected window",
            ));
        }
        Ok(hit)
    };
    let initial_hit = guard()?;
    unsafe { SetCursorPos(args.x, args.y) }.map_err(|error| os("SCREEN_INPUT_FAILED", error))?;
    let mut hit = HWND::default();
    for i in 0..count {
        if i != 0 {
            std::thread::sleep(Duration::from_millis(50));
        }
        hit = guard()?;
        input::require_cursor(point)?;
        if (separate && hit != initial_hit) || unsafe { GetForegroundWindow() } != foreground {
            return Err(ToolError::new(
                "SCREEN_HIT_TARGET_MISMATCH",
                "The verified hit or foreground changed before input",
            ));
        }
        // Send down and up together so no mouse button is held between guard checks.
        send_input(&[mouse_event(down), mouse_event(up)], "SCREEN_INPUT_FAILED")?;
    }
    let root = unsafe { GetAncestor(window, GA_ROOTOWNER) };
    let foreground_root = unsafe { GetAncestor(foreground, GA_ROOTOWNER) };
    let mut result = json!({"guard":{"expectedForegroundWindowHandle":hex(foreground),"actualForegroundWindowHandle":hex(foreground),
        "expectedRootOwnerWindowHandle":hex(foreground_root),"actualRootOwnerWindowHandle":hex(foreground_root),
        "title":name,"processId":process,"processName":processes()?.get(&process).map_or("",String::as_str)},
        "virtualScreenBounds":bounds(virtual_screen(&monitors)),"monitorIndex":index,"x":args.x,"y":args.y,
        "hitWindowHandle":hex(hit),"hitRootOwnerWindowHandle":hex(root),"button":button,"clickCount":count,"clicked":true});
    if let Some(surface) = shell_surface {
        result["guard"]["expectedHitWindowHandle"] = json!(hex(window));
        result["guard"]["shellSurface"] = json!(surface.name());
    }
    Ok(result)
}

fn mouse_event(flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn send_input(events: &[INPUT], code: &'static str) -> ToolResult<()> {
    if events.is_empty()
        || unsafe { SendInput(events, size_of::<INPUT>() as i32) } as usize == events.len()
    {
        Ok(())
    } else {
        Err(ToolError::new(
            code,
            "Windows did not accept all input events",
        ))
    }
}

fn keyboard(command: &str, args: Keyboard, legacy: Option<&holds::Legacy>) -> ToolResult {
    let window = handle(&args.window_handle)?;
    let process = pid(window);
    let typing = command == "UiTypeTextCommand";
    let mut keyboard = Vec::new();
    let keys = args.keys.as_deref().unwrap_or_default();
    let text = args.text.as_deref().unwrap_or_default();
    let mut typed = 0;
    if typing {
        if text.is_empty() || text.len() > 32 * 1024 || text.contains('\0') {
            return Err(ToolError::invalid(
                "text must contain 1 to 32768 bytes without NUL",
            ));
        }
    } else {
        let mut chord = Vec::new();
        let mut names = keys.split('+').peekable();
        while let Some(name) = names.next() {
            let code = key_code(name.trim(), names.peek().is_some())
                .ok_or_else(|| ToolError::invalid(format!("Unsupported key '{name}'")))?;
            if chord.contains(&code) || chord.len() >= 5 {
                return Err(ToolError::invalid("Invalid key chord"));
            }
            chord.push(code);
        }
        for &key in &chord {
            keyboard.push(key_event(key, 0, extended_key(key)));
        }
        for &key in chord.iter().rev() {
            keyboard.push(key_event(key, 0, extended_key(key) | KEYEVENTF_KEYUP));
        }
    }

    let identity = window_identity(window)?;
    if args.focus_window.unwrap_or(true) {
        if !typing
            && !args.selector.has_filter()
            && snap::recover(window, legacy)?
            && matches!(keys.trim().to_ascii_uppercase().as_str(), "ESC" | "ESCAPE")
        {
            return Ok(
                json!({"windowHandle":hex(window),"keys":keys,"snapDismissed":true,"inputsSent":2,"targetedControl":false}),
            );
        }
        focus(window)?;
    }
    shell::require_input_desktop(&[window])?;
    require_foreground(window)?;
    if pid(window) != process {
        return Err(ToolError::new(
            "UI_FOREGROUND_MISMATCH",
            "Window process changed",
        ));
    }
    let targeted = args.selector.has_filter();
    let mut target = if targeted {
        uia::focus_control(window, &args.selector)?
    } else if typing {
        uia::focused_control(window)?
    } else {
        json!({})
    };
    let guard = || {
        require_foreground(window)?;
        if pid(window) != process {
            return Err(ToolError::new(
                "UI_FOREGROUND_MISMATCH",
                "Window process changed",
            ));
        }
        Ok(())
    };
    if typing {
        // Each character's UTF-16 units are kept in a single input sequence.
        for ch in text.chars() {
            guard()?;
            keyboard.clear();
            let mut encoded = [0u16; 2];
            for &mut unit in ch.encode_utf16(&mut encoded) {
                keyboard.push(key_event(0, unit, KEYEVENTF_UNICODE));
                keyboard.push(key_event(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                typed += 1;
            }
            send_input(&keyboard, "UI_KEYBOARD_INPUT_FAILED")?;
        }
    } else {
        guard()?;
        send_input(&keyboard, "UI_KEYBOARD_INPUT_FAILED")?;
        if matches!(
            keys.to_ascii_uppercase().replace(' ', "").as_str(),
            "WIN+Z" | "LWIN+Z" | "RWIN+Z"
        ) && let Some(hwnd) = snap::observe(window, identity)
        {
            target["shellSurface"] = json!("snapLayout");
            target["foregroundWindowHandle"] = json!(hwnd);
        }
    }
    target["windowHandle"] = json!(hex(window));
    if typing {
        target["characterCount"] = json!(typed);
        target["inputsSent"] = json!(typed * 2);
    } else {
        target["keys"] = json!(keys);
        target["inputsSent"] = json!(keyboard.len());
        target["targetedControl"] = json!(targeted);
    }
    Ok(target)
}

fn key_event(key: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(key),
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn extended_key(key: u16) -> KEYBD_EVENT_FLAGS {
    if matches!(key, 0x21..=0x28 | 0x2d..=0x2e | 0x5b..=0x5c) {
        KEYEVENTF_EXTENDEDKEY
    } else {
        KEYBD_EVENT_FLAGS(0)
    }
}

fn key_code(name: &str, modifier: bool) -> Option<u16> {
    let upper = name.to_ascii_uppercase();
    match upper.as_str() {
        "WIN" | "LWIN" => return Some(VK_LWIN.0),
        "RWIN" => return Some(VK_RWIN.0),
        _ => {}
    }
    if modifier {
        return match upper.as_str() {
            "CTRL" | "CONTROL" => Some(0x11),
            "ALT" => Some(0x12),
            "SHIFT" => Some(0x10),
            _ => None,
        };
    }
    if upper.len() == 1 && upper.as_bytes()[0].is_ascii_alphanumeric() {
        return Some(u16::from(upper.as_bytes()[0]));
    }
    if let Some(number) = upper
        .strip_prefix('F')
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|n| (1..=24).contains(n))
    {
        return Some(0x6f + number);
    }
    match upper.as_str() {
        "BACKSPACE" => Some(8),
        "TAB" => Some(9),
        "ENTER" | "RETURN" => Some(13),
        "ESC" | "ESCAPE" => Some(27),
        "SPACE" => Some(32),
        "PAGEUP" | "PGUP" => Some(33),
        "PAGEDOWN" | "PGDN" => Some(34),
        "END" => Some(35),
        "HOME" => Some(36),
        "LEFT" => Some(37),
        "UP" => Some(38),
        "RIGHT" => Some(39),
        "DOWN" => Some(40),
        "INSERT" => Some(45),
        "DELETE" | "DEL" => Some(46),
        _ => None,
    }
}

fn clipboard() -> ToolResult<Clipboard> {
    Clipboard::new().map_err(|error| os("CLIPBOARD_UNAVAILABLE", error))
}

fn truncate_utf16(text: &str, mut remaining: usize) -> &str {
    for (index, ch) in text.char_indices() {
        if ch.len_utf16() > remaining {
            return &text[..index];
        }
        remaining -= ch.len_utf16();
    }
    text
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WindowArgs {
    window_handle: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct WindowList {
    pub(crate) include_invisible: bool,
    pub(crate) include_untitled: bool,
    pub(crate) max_windows: Option<i32>,
    pub(crate) compact: bool,
    pub(crate) title_contains: Option<String>,
    pub(crate) process_name: Option<String>,
    pub(crate) offset: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MoveWindow {
    expected_process_id: Option<u32>,
    window_handle: String,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    restore_if_needed: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Screenshot {
    #[serde(default)]
    window_only: bool,
    #[serde(default)]
    grayscale: bool,
    #[serde(default)]
    diff: bool,
    previous_tiles: Option<String>,
    ocr: Option<String>,
    #[serde(default)]
    compact: bool,
    if_frame_hash: Option<String>,
    expected_process_id: Option<u32>,
    #[cfg(feature = "dev-live-preview")]
    preview_pid: Option<u32>,
    window_handle: Option<String>,
    monitor_index: Option<i32>,
    x: Option<i32>,
    y: Option<i32>,
    width: Option<i32>,
    height: Option<i32>,
    max_width: Option<i32>,
    max_height: Option<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Click {
    expected_foreground_window_handle: String,
    expected_hit_window_handle: Option<String>,
    x: i32,
    y: i32,
    monitor_index: Option<i32>,
    button: Option<String>,
    click_count: Option<i32>,
    expected_process_id: Option<u32>,
    expected_window_title: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Keyboard {
    window_handle: String,
    text: Option<String>,
    keys: Option<String>,
    focus_window: Option<bool>,
    #[serde(flatten)]
    selector: uia::Selector,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClipboardArgs {
    max_characters: Option<i32>,
    text: Option<String>,
    verify: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProcessList {
    #[serde(default)]
    compact: bool,
    offset: Option<usize>,
    name_contains: Option<String>,
    include_windowless: Option<bool>,
    max_results: Option<i32>,
}

// Transport fixture. Only a private hidden control, no foreground or SendInput.
// Paint from this HWND alone, never fall back to screen pixels.
#[cfg(all(test, feature = "dev-execution"))]
pub(crate) fn lab_checkbox(name: &str, args: &Value, permit: bool) -> ToolResult {
    use windows::core::w;
    assert_eq!(name, "screen_click");
    assert_eq!(args["expectedForegroundWindowHandle"], "0x123");
    assert_eq!(
        (args["x"].as_i64(), args["y"].as_i64()),
        (Some(8), Some(12))
    );
    unsafe {
        let h = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("BUTTON"),
            w!("AgentBridge synthetic checkbox"),
            WS_POPUP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            0,
            0,
            960,
            540,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        // A hidden button cannot receive a physical click. Model its change
        // explicitly and verify it before measuring its real PNG response.
        SendMessageW(h, BM_SETCHECK, Some(WPARAM(1)), None);
        let checked = SendMessageW(h, BM_GETCHECK, None, None).0;
        let rgb = if args["autoScreenshot"] == "window" {
            assert!(permit);
            // PrintWindow can refuse invisible top-level controls. Ask our
            // own button to paint its client into a private zeroed DIB.
            let dc = CreateCompatibleDC(None);
            assert!(!dc.is_invalid());
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: 960,
                    biHeight: -540,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bmp =
                CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let old = SelectObject(dc, bmp.into());
            assert!(!old.is_invalid());
            std::ptr::write_bytes(bits.cast::<u8>(), 255, 960 * 540 * 4);
            SendMessageW(
                h,
                WM_PRINTCLIENT,
                Some(WPARAM(dc.0 as usize)),
                Some(LPARAM((PRF_CLIENT | PRF_ERASEBKGND) as isize)),
            );
            let _ = GdiFlush();
            let mut rgb = vec![0; 960 * 540 * 3];
            bgra_to_rgb(
                std::slice::from_raw_parts(bits.cast::<u8>(), 960 * 540 * 4),
                &mut rgb,
            );
            let _ = SelectObject(dc, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(dc);
            Some(rgb)
        } else {
            None
        };
        DestroyWindow(h).unwrap();
        assert_eq!(checked, 1);
        let mut result = json!({"clicked":true});
        if let Some(rgb) = rgb {
            assert!(rgb.windows(2).any(|v| v[0] != v[1]));
            let png = encode_png(&rgb, 960, 540)?;
            result["feedback"] = json!({"status":"captured","byteLength":png.len()});
            result["pngBase64"] = json!(STANDARD.encode(png));
        }
        Ok(result)
    }
}

#[cfg(test)]
mod click_tests {
    use super::*;
    use std::sync::mpsc;
    use windows::core::w;

    #[test]
    fn windows_keys_are_extended_for_both_standalone_keys_and_chords() {
        for (name, expected) in [("WIN", VK_LWIN), ("LWIN", VK_LWIN), ("RWIN", VK_RWIN)] {
            for modifier in [true, false] {
                let key = key_code(name, modifier).unwrap();
                assert_eq!(key, expected.0);
                let down = key_event(key, 0, extended_key(key));
                let up = key_event(key, 0, extended_key(key) | KEYEVENTF_KEYUP);
                unsafe {
                    assert_eq!(down.Anonymous.ki.dwFlags, KEYEVENTF_EXTENDEDKEY);
                    assert_eq!(
                        up.Anonymous.ki.dwFlags,
                        KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "requires the active interactive Windows desktop"]
    fn foreground_window_click_toggles_a_real_win32_checkbox() {
        with_checkbox(false, false, false)
    }

    #[test]
    #[ignore = "requires the active interactive Windows desktop"]
    fn input_leases_on_safe_windows_fixture() {
        with_checkbox(true, false, false)
    }

    #[test]
    #[ignore = "requires the active interactive Windows desktop"]
    fn feedback_windows_fixture() {
        with_checkbox(false, true, false)
    }

    #[test]
    #[ignore = "requires an isolated Debug data directory and the interactive Windows desktop"]
    fn capture_modes_benchmark() {
        assert!(cfg!(debug_assertions) && std::env::var_os("AGENTBRIDGE_DEV_DATA_DIR").is_some());
        with_checkbox(false, true, true)
    }

    #[cfg(feature = "dev-execution")]
    #[test]
    #[ignore = "isolated dev data and interactive desktop only"]
    fn benchmark_execution_checkbox() {
        assert!(cfg!(debug_assertions) && std::env::var_os("AGENTBRIDGE_DEV_DATA_DIR").is_some());
        with_checkbox_mode(false, true, false, true, false)
    }

    #[test]
    #[ignore = "interactive Snap Layout fixture"]
    fn snap_layout_fixture() {
        with_checkbox_mode(false, true, false, false, true)
    }

    fn snap_case(window: &str) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let a = std::sync::Arc::new(crate::tools::Agent::new(
            crate::files::Workspaces::new(vec![]).unwrap(),
            true,
        ));
        let call = |name: &str, args: Value| {
            let t = crate::tools::TOOLS.iter().find(|t| t.name == name).unwrap();
            t.validate_local(args.as_object().unwrap()).unwrap();
            rt.block_on(a.execute(t, args))
        };
        let hot = |w: &str, k: &str| {
            call(
                "ui_hotkey",
                json!({"windowHandle":w,"keys":k,"focusWindow":false,"autoScreenshot":"off"}),
            )
        };
        let target = handle(window).unwrap();
        assert!(wait_until(Duration::from_secs(2), || !(1..=254)
            .any(|key| unsafe { GetAsyncKeyState(key) } < 0)));
        for mode in 0..3 {
            let result = hot(window, "WIN+Z").unwrap();
            assert_eq!(result["shellSurface"], "snapLayout", "{result}");
            let popup = result["foregroundWindowHandle"].as_str().unwrap();
            let f = handle(popup).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(unsafe { GetForegroundWindow() }, f);
            let list = call("window_list", json!({})).unwrap();
            assert!(
                list["windows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["windowHandle"] == popup
                        && row["shellSurface"] == "snapLayout"
                        && row["isForeground"] == true)
            );
            assert_eq!(
                hot(window, "F24").unwrap_err().code(),
                "UI_FOREGROUND_MISMATCH"
            );
            match mode {
                0 => {
                    call(
                        "window_focus",
                        json!({"windowHandle":window,"autoScreenshot":"off"}),
                    )
                    .unwrap();
                }
                1 => {
                    hot(popup, "ESC").unwrap();
                }
                _ => {
                    let r = call(
                        "ui_hotkey",
                        json!({"windowHandle":window,"keys":"ESC","autoScreenshot":"off"}),
                    )
                    .unwrap();
                    assert_eq!(r["snapDismissed"], true);
                }
            }
            assert!(wait_until(Duration::from_secs(1), || unsafe {
                GetForegroundWindow()
            } == target));
            hot(window, "F24").unwrap();
            eprintln!("Snap mode {mode}: exact popup, rejected wrong target, restored app");
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    fn with_checkbox(leases: bool, feedback_test: bool, bench: bool) {
        with_checkbox_mode(leases, feedback_test, bench, false, false)
    }

    fn with_checkbox_mode(
        leases: bool,
        feedback_test: bool,
        bench: bool,
        _execution: bool,
        snap: bool,
    ) {
        enable_physical_coordinates();
        let list = monitors().unwrap();
        let monitor = list
            .iter()
            .find(|monitor| !monitor.primary)
            .unwrap_or(&list[0]);
        let origin = monitor.work;
        let (ready, handle) = mpsc::channel();
        let (stop, stopped) = mpsc::channel::<()>();
        let borderless = !leases && !feedback_test;
        let window_thread = std::thread::spawn(move || unsafe {
            let window = CreateWindowExW(
                (if snap {
                    WS_EX_APPWINDOW
                } else if bench {
                    WS_EX_APPWINDOW
                } else {
                    WS_EX_TOOLWINDOW
                }) | WS_EX_TOPMOST,
                w!("STATIC"),
                w!("AgentBridge physical click test"),
                if snap {
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE
                } else if borderless {
                    WS_POPUP
                } else {
                    WS_POPUP | WS_CAPTION | WS_VISIBLE
                },
                origin.left + 30,
                origin.top + 30,
                if bench || snap { 960 } else { 240 },
                if bench || snap { 540 } else { 140 },
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let checkbox = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("AgentBridge checkbox"),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                10,
                10,
                200,
                30,
                Some(window),
                None,
                None,
                None,
            )
            .unwrap();
            if feedback_test {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("EDIT"),
                    w!(""),
                    WS_CHILD | WS_VISIBLE | WS_BORDER,
                    10,
                    55,
                    200,
                    27,
                    Some(window),
                    None,
                    None,
                    None,
                )
                .unwrap();
            }
            let peer = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                w!("STATIC"),
                w!("AgentBridge focus peer fixture"),
                WS_POPUP | WS_CAPTION | WS_VISIBLE,
                origin.left + if bench || snap { 1000 } else { 290 },
                origin.top + 30,
                235,
                120,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            if borderless {
                let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
            } else {
                let _ = SetForegroundWindow(window);
            }
            ready.send((hex(window), hex(checkbox), hex(peer))).unwrap();
            let mut message = MSG::default();
            while matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = DestroyWindow(peer);
            let _ = DestroyWindow(window);
        });
        let (window, checkbox, peer) = handle.recv_timeout(Duration::from_secs(4)).unwrap();
        let child = self::handle(&checkbox).unwrap();
        let box_rect = rect(child).unwrap();
        let fixture = self::handle(&window).unwrap();
        // Exercise real activation. A caption click would hide a failed focus request.
        let activate = || -> ToolResult<()> {
            execute("WindowFocusCommand", json!({"windowHandle":window}))?;
            require_foreground(fixture)
        };
        if leases || feedback_test {
            let mut old = POINT::default();
            unsafe { GetCursorPos(&mut old) }.unwrap();
            let result = std::panic::catch_unwind(|| {
                activate().unwrap();
                if snap {
                    snap_case(&window);
                    return;
                }
                #[cfg(feature = "dev-execution")]
                if _execution {
                    crate::execution::tests::desktop_bench(
                        &window,
                        box_rect.left + 8,
                        (box_rect.top + box_rect.bottom) / 2,
                        || unsafe { SendMessageW(child, BM_GETCHECK, None, None) }.0,
                    );
                    return;
                }
                if bench {
                    feedback::benchmark(&window, box_rect);
                    return;
                }
                if feedback_test {
                    feedback::windows_fixture(&window, &peer, box_rect);
                    return;
                }
                holds::tests::windows_fixture(&window, &peer);
            });
            let _ = stop.send(());
            window_thread.join().unwrap();
            let _ = unsafe { SetCursorPos(old.x, old.y) };
            if let Err(panic) = result {
                std::panic::resume_unwind(panic)
            }
            return;
        }
        let clicked = activate().and_then(|()| {
            let peer_window = self::handle(&peer)?;
            let (thread, process) = window_identity(peer_window)?;
            assert!(!request_foreground_via_input_queue(
                peer_window,
                (thread, process.wrapping_add(1)),
                fixture,
            )?);
            require_foreground(fixture)?;
            assert_eq!(
                execute("WindowFocusCommand", json!({"windowHandle":peer}))?["isForeground"],
                true
            );
            assert_eq!(
                execute("WindowFocusCommand", json!({"windowHandle":window}))?["isForeground"],
                true
            );
            assert_eq!(
                execute("WindowFocusCommand", json!({"windowHandle":checkbox}))
                    .unwrap_err()
                    .code(),
                "WINDOW_FOCUS_FAILED"
            );
            execute(
                "ScreenClickCommand",
                json!({
                    "expectedForegroundWindowHandle":window,"expectedProcessId":std::process::id(),
                    "expectedWindowTitle":"AgentBridge physical click test",
                    "x":box_rect.left+8,"y":(box_rect.top+box_rect.bottom)/2
                }),
            )
        });
        let checked = || unsafe { SendMessageW(child, BM_GETCHECK, None, None) }.0;
        let wait_checked = |expected| {
            wait_until(Duration::from_millis(500), || checked() == expected);
            checked()
        };
        let state = if clicked.is_ok() {
            wait_checked(1)
        } else {
            checked()
        };
        let finish = || -> ToolResult<(isize, isize)> {
            let area = rect(fixture)?;
            execute(
                "WindowClickCommand",
                json!({
                    "windowHandle":window, "expectedProcessId":std::process::id(),
                    "expectedWindowTitle":"AgentBridge physical click test",
                    "x":box_rect.left+8-area.left,"y":(box_rect.top+box_rect.bottom)/2-area.top
                }),
            )?;
            let after_click = wait_checked(0);
            let hotkey = execute(
                "UiPressKeyCommand",
                json!({
                    "windowHandle":window,"keys":"SPACE","name":"AgentBridge checkbox","controlType":"CheckBox"
                }),
            )?;
            assert_eq!(hotkey["inputsSent"], 2);
            let after_key = wait_checked(1);
            Ok((after_click, after_key))
        };
        let follow_up = if clicked.is_ok() {
            finish().map(Some)
        } else {
            Ok(None)
        };
        let _ = stop.send(());
        window_thread.join().unwrap();
        assert_eq!(clicked.unwrap()["clicked"], true);
        assert_eq!(state, 1, "The real checkbox must receive the click");
        assert_eq!(follow_up.unwrap(), Some((0, 1)));
    }

    #[test]
    #[ignore = "requires the active interactive Windows desktop"]
    fn maximized_window_is_restored_and_moved_in_one_call() {
        enable_physical_coordinates();
        let list = monitors().unwrap();
        let area = list
            .iter()
            .find(|monitor| !monitor.primary)
            .unwrap_or(&list[0])
            .work;
        let (ready, receiver) = mpsc::channel();
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = std::thread::spawn(move || unsafe {
            let window = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("AgentBridge restore fixture"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_MAXIMIZE,
                area.left + 45,
                area.top + 45,
                400,
                240,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            ready.send(hex(window)).unwrap();
            let mut message = MSG::default();
            while matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = DestroyWindow(window);
        });
        let handle = receiver.recv_timeout(Duration::from_secs(4)).unwrap();
        let x = area.left + 65;
        let y = area.top + 65;
        let moved = execute(
            "WindowMoveCommand",
            json!({"windowHandle":handle,"x":x,"y":y,"width":430,"height":255}),
        );
        let actual = rect(self::handle(&handle).unwrap());
        let _ = stop.send(());
        thread.join().unwrap();
        let result = moved.unwrap();
        assert_eq!(result["wasMaximized"], true);
        assert_eq!(result["restored"], true);
        assert_eq!(
            result["bounds"],
            json!({"x":x,"y":y,"width":430,"height":255})
        );
        assert_eq!(bounds(actual.unwrap()), result["bounds"]);
    }
}
