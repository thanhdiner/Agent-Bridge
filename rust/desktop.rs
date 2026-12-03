use std::{ffi::c_void, mem::size_of, time::Duration};

#[path = "desktop_input.rs"]
mod input;
#[path = "desktop_process.rs"]
mod process;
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
        System::{Diagnostics::ToolHelp::*, RemoteDesktop::ProcessIdToSessionId},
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

pub fn execute(command: &str, args: Value) -> ToolResult {
    match command {
        "WindowListCommand" => window_list(parse(args)?),
        "WindowFocusCommand" => {
            let args: WindowArgs = parse(args)?;
            let window = handle(&args.window_handle)?;
            let previous = unsafe { GetForegroundWindow() };
            let minimized = unsafe { IsIconic(window).as_bool() };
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
        | "ScreenScrollCommand" => input::execute(command, args),
        "UiTypeTextCommand" | "UiPressKeyCommand" => keyboard(command, parse(args)?),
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
    unsafe {
        if IsIconic(window).as_bool() {
            let _ = ShowWindowAsync(window, SW_RESTORE);
        }
        let _ = SetForegroundWindow(window);
    }
    for _ in 0..10 {
        if require_foreground(window).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err(ToolError::new(
        "WINDOW_FOCUS_FAILED",
        "Windows did not grant foreground access",
    ))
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

fn processes() -> ToolResult<std::collections::HashMap<u32, String>> {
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
    for (z, window) in windows()?.into_iter().enumerate() {
        let visible = unsafe { IsWindowVisible(window).as_bool() };
        let cloaked = cloaked(window);
        if !args.include_invisible && (!visible || cloaked) {
            continue;
        }
        let title = title(window);
        if !args.include_untitled && title.is_empty() {
            continue;
        }
        let Ok(rect) = rect(window) else { continue };
        if entries.len() == max {
            truncated = true;
            break;
        }
        let pid = pid(window);
        let mut class = [0u16; 256];
        unsafe { GetClassNameW(window, &mut class) };
        entries.push(json!({"windowHandle":hex(window),"windowHandleDecimal":(window.0 as usize).to_string(),
            "title":title,"processId":pid,"processName":processes.get(&pid).map_or("",String::as_str),
            "className":wide(&class),"bounds":bounds(rect),"isVisible":visible,
            "isEnabled":unsafe { IsWindowEnabled(window).as_bool() },
            "isCloaked":cloaked,"isMinimized":unsafe { IsIconic(window).as_bool() },
            "isMaximized":unsafe { IsZoomed(window).as_bool() },"isForeground":window == foreground,"zOrder":z}));
    }
    Ok(json!({"windows":entries,"count":entries.len(),"maxWindows":max,"truncated":truncated}))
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
    let truncated = list.len() > limit;
    list.truncate(limit);
    let entries: Vec<_> = list.iter().map(|(pid, name)| {
        let window = by_process.get(pid);
        let mut session = 0;
        let known = unsafe { ProcessIdToSessionId(*pid, &mut session).is_ok() };
        json!({"processId":pid,"processName":name,"sessionId":known.then_some(session),
            "mainWindowHandle":window.map(|(handle,_)|handle),"mainWindowTitle":window.map(|(_,title)|title)})
    }).collect();
    Ok(json!({"count":entries.len(),"truncated":truncated,"processes":entries}))
}

fn move_window(args: MoveWindow) -> ToolResult {
    let window = handle(&args.window_handle)?;
    let w = within(args.width, 1, 100_000, "width")?;
    let h = within(args.height, 1, 100_000, "height")?;
    let x = within(args.x, -100_000, 100_000, "x")?;
    let y = within(args.y, -100_000, 100_000, "y")?;
    let minimized = unsafe { IsIconic(window).as_bool() };
    let maximized = unsafe { IsZoomed(window).as_bool() };
    let restore = (minimized || maximized) && args.restore_if_needed.unwrap_or(true);
    if restore {
        let _ = unsafe { ShowWindowAsync(window, SW_RESTORE) };
    }
    unsafe { SetWindowPos(window, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE) }
        .map_err(|error| os("WINDOW_MOVE_FAILED", error))?;
    Ok(
        json!({"windowHandle":hex(window),"wasMinimized":minimized,"wasMaximized":maximized,
        "restored":restore,"bounds":bounds(rect(window)?)}),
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

fn screenshot(args: Screenshot) -> ToolResult {
    let monitors = monitors()?;
    let screen = virtual_screen(&monitors);
    let window = args.window_handle.as_deref().map(handle).transpose()?;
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
    let (mode, area) = if let Some(window) = window {
        if unsafe { IsIconic(window).as_bool() || !IsWindowVisible(window).as_bool() }
            || cloaked(window)
        {
            return Err(ToolError::new(
                "WINDOW_SCREENSHOT_FAILED",
                "Window is minimized, hidden, or cloaked",
            ));
        }
        let area = intersection(rect(window)?, screen).ok_or_else(|| {
            ToolError::new(
                "WINDOW_SCREENSHOT_FAILED",
                "Window is outside the virtual screen",
            )
        })?;
        ("window", area)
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
    let original_w = area.right - area.left;
    let original_h = area.bottom - area.top;
    let scale = 1.0_f64
        .min(f64::from(max_w) / f64::from(original_w))
        .min(f64::from(max_h) / f64::from(original_h))
        .min((4_000_000.0 / (f64::from(original_w) * f64::from(original_h))).sqrt());
    let w = ((f64::from(original_w) * scale).floor() as i32).max(1);
    let h = ((f64::from(original_h) * scale).floor() as i32).max(1);
    let png = capture_png(area, w, h)?;
    if png.len() > 6 * 1024 * 1024 {
        return Err(ToolError::new(
            "SCREEN_SCREENSHOT_TOO_LARGE",
            "Lower maxWidth or maxHeight",
        ));
    }
    let mut result = json!({"bounds":bounds(area),"originalWidth":original_w,"originalHeight":original_h,
        "width":w,"height":h,"scaled":w != original_w || h != original_h,"captureMethod":"ScreenBitBlt",
        "mimeType":"image/png","byteLength":png.len(),"sha256":sha256(&png),"pngBase64":STANDARD.encode(png)});
    if let Some(window) = window {
        let pid = pid(window);
        result["windowHandle"] = json!(hex(window));
        result["title"] = json!(title(window));
        result["processId"] = json!(pid);
        result["processName"] = json!(processes()?.get(&pid).map_or("", String::as_str));
        result["wasMinimized"] = json!(false);
    } else {
        result["captureMode"] = json!(mode);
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
    const CODE: &str = "SCREEN_SCREENSHOT_FAILED";
    struct Screen(HDC);
    impl Drop for Screen {
        fn drop(&mut self) {
            unsafe {
                ReleaseDC(None, self.0);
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

    let screen = Screen(unsafe { GetDC(None) });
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
        let copied = StretchBlt(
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
            SRCCOPY | CAPTUREBLT,
        )
        .as_bool();
        let _ = SelectObject(memory.0, previous);
        if !copied || !GdiFlush().as_bool() {
            return Err(ToolError::new(CODE, "Windows could not copy screen pixels"));
        }
        std::slice::from_raw_parts(bits.cast::<u8>(), (width * height * 4) as usize)
    };
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    for px in bitmap_pixels.as_chunks::<4>().0 {
        rgb.extend([px[2], px[1], px[0]]);
    }
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, width as u32, height as u32);
    encoder.set_color(png::ColorType::Rgb);
    let mut writer = encoder.write_header().map_err(|error| os(CODE, error))?;
    writer
        .write_image_data(&rgb)
        .map_err(|error| os(CODE, error))?;
    writer.finish().map_err(|error| os(CODE, error))?;
    Ok(png)
}

fn click(args: Click) -> ToolResult {
    let window = handle(&args.expected_foreground_window_handle)?;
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
    let name = title(window);
    let point = POINT {
        x: args.x,
        y: args.y,
    };
    let guard = || -> ToolResult<HWND> {
        if unsafe { GetForegroundWindow() } != window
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
        if !contains(rect(window)?, point.x, point.y)
            || unsafe { GetAncestor(hit, GA_ROOT) } != window
        {
            return Err(ToolError::new(
                "SCREEN_HIT_TARGET_MISMATCH",
                "Point does not hit the expected window",
            ));
        }
        Ok(hit)
    };
    guard()?;
    unsafe { SetCursorPos(args.x, args.y) }.map_err(|error| os("SCREEN_INPUT_FAILED", error))?;
    let mut hit = HWND::default();
    for i in 0..count {
        if i != 0 {
            std::thread::sleep(Duration::from_millis(50));
        }
        hit = guard()?;
        // Send down and up together so no mouse button is held between guard checks.
        send_input(&[mouse_event(down), mouse_event(up)], "SCREEN_INPUT_FAILED")?;
    }
    let root = unsafe { GetAncestor(window, GA_ROOTOWNER) };
    Ok(
        json!({"guard":{"expectedForegroundWindowHandle":hex(window),"actualForegroundWindowHandle":hex(window),
        "expectedRootOwnerWindowHandle":hex(root),"actualRootOwnerWindowHandle":hex(root),
        "title":name,"processId":process,"processName":processes()?.get(&process).map_or("",String::as_str)},
        "virtualScreenBounds":bounds(virtual_screen(&monitors)),"monitorIndex":index,"x":args.x,"y":args.y,
        "hitWindowHandle":hex(hit),"hitRootOwnerWindowHandle":hex(root),"button":button,"clickCount":count,"clicked":true}),
    )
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

fn keyboard(command: &str, args: Keyboard) -> ToolResult {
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

    if args.focus_window.unwrap_or(true) {
        focus(window)?;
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
    if matches!(key, 0x21..=0x28 | 0x2d..=0x2e | 0x5b) {
        KEYEVENTF_EXTENDEDKEY
    } else {
        KEYBD_EVENT_FLAGS(0)
    }
}

fn key_code(name: &str, modifier: bool) -> Option<u16> {
    let upper = name.to_ascii_uppercase();
    if modifier {
        return match upper.as_str() {
            "CTRL" | "CONTROL" => Some(0x11),
            "ALT" => Some(0x12),
            "SHIFT" => Some(0x10),
            "WIN" => Some(0x5b),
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
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MoveWindow {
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
    name_contains: Option<String>,
    include_windowless: Option<bool>,
    max_results: Option<i32>,
}
