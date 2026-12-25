use std::{collections::HashMap, ffi::c_void, mem::size_of};

use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, LPARAM},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            RemoteDesktop::{
                ProcessIdToSessionId, WTSActive, WTSConnectState, WTSFreeMemory,
                WTSQuerySessionInformationW,
            },
            StationsAndDesktops::{
                CloseDesktop, DESKTOP_READOBJECTS, GetProcessWindowStation, GetThreadDesktop,
                GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
            },
            SystemInformation::GetWindowsDirectoryW,
            Threading::{
                GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
        },
        UI::WindowsAndMessaging::{
            EnumThreadWindows, GetClassNameW, GetWindowThreadProcessId, IsWindowVisible,
        },
    },
    core::{BOOL, PWSTR},
};

use crate::tools::{ToolError, ToolResult};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Surface {
    StartMenu,
    Taskbar,
    StartSearch,
    ExplorerFlyout,
}

impl Surface {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::StartMenu => "startMenu",
            Self::Taskbar => "taskbar",
            Self::StartSearch => "startSearch",
            Self::ExplorerFlyout => "explorerFlyout",
        }
    }
}

pub(super) fn class(window: HWND) -> String {
    let mut class = [0u16; 256];
    let length = unsafe { GetClassNameW(window, &mut class) }.max(0) as usize;
    String::from_utf16_lossy(&class[..length])
}

pub(super) fn host_windows(processes: &HashMap<u32, String>) -> Vec<HWND> {
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }) else {
        return Vec::new();
    };
    unsafe extern "system" fn collect(window: HWND, data: LPARAM) -> BOOL {
        if unsafe { IsWindowVisible(window) }.as_bool() {
            unsafe { &mut *(data.0 as *mut Vec<HWND>) }.push(window);
        }
        BOOL(1)
    }
    let mut windows = Vec::new();
    let mut thread = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut next = unsafe { Thread32First(snapshot, &mut thread) };
    while next.is_ok() {
        if processes
            .get(&thread.th32OwnerProcessID)
            .is_some_and(|name| {
                name.eq_ignore_ascii_case("StartMenuExperienceHost")
                    || name.eq_ignore_ascii_case("SearchHost")
            })
        {
            let _ = unsafe {
                EnumThreadWindows(
                    thread.th32ThreadID,
                    Some(collect),
                    LPARAM((&mut windows as *mut Vec<HWND>) as isize),
                )
            };
        }
        thread.dwSize = size_of::<THREADENTRY32>() as u32;
        next = unsafe { Thread32Next(snapshot, &mut thread) };
    }
    let _ = unsafe { CloseHandle(snapshot) };
    windows
}

pub(super) fn surface(class: &str, process: u32) -> Option<Surface> {
    let kind = match class {
        "XamlExplorerHostIslandWindow" => Surface::ExplorerFlyout,
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" => Surface::Taskbar,
        "Windows.UI.Core.CoreWindow" | "StartMenuExperienceHost" => Surface::StartMenu,
        _ => return None,
    };
    let mut image = [0u16; 1024];
    let mut len = image.len() as u32;
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process) }.ok()?;
    let result = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(image.as_mut_ptr()),
            &mut len,
        )
    };
    let _ = unsafe { CloseHandle(handle) };
    result.ok()?;
    let image = String::from_utf16_lossy(&image[..len as usize]).to_ascii_lowercase();
    let mut system = [0u16; 1024];
    let len = unsafe { GetWindowsDirectoryW(Some(&mut system)) } as usize;
    if len == 0 || len >= system.len() {
        return None;
    }
    let system = String::from_utf16_lossy(&system[..len]).to_ascii_lowercase();
    let relative = image.strip_prefix(&system)?.strip_prefix('\\')?;
    match (kind, relative) {
        (Surface::ExplorerFlyout, "explorer.exe")
        | (Surface::Taskbar, "explorer.exe")
        | (
            Surface::StartMenu,
            "systemapps\\microsoft.windows.startmenuexperiencehost_cw5n1h2txyewy\\startmenuexperiencehost.exe",
        ) => Some(kind),
        (
            Surface::StartMenu,
            "systemapps\\microsoftwindows.client.cbs_cw5n1h2txyewy\\searchhost.exe",
        ) => Some(Surface::StartSearch),
        _ => None,
    }
}

fn named_object(handle: HANDLE, expected: &str) -> bool {
    let mut name = [0u16; 128];
    unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            Some(name.as_mut_ptr().cast::<c_void>()),
            size_of::<[u16; 128]>() as u32,
            None,
        )
    }
    .is_ok()
        && String::from_utf16_lossy(
            &name[..name.iter().position(|&ch| ch == 0).unwrap_or(name.len())],
        )
        .eq_ignore_ascii_case(expected)
}

pub(crate) fn require_input_desktop(windows: &[HWND]) -> ToolResult<()> {
    let unavailable = || {
        ToolError::new(
            "SCREEN_DESKTOP_MISMATCH",
            "Input requires the active interactive Windows session and its Default desktop",
        )
    };
    let mut session = 0;
    unsafe { ProcessIdToSessionId(std::process::id(), &mut session) }.map_err(|_| unavailable())?;
    if session == 0 {
        return Err(unavailable());
    }
    let (mut state, mut size) = (PWSTR::null(), 0);
    unsafe { WTSQuerySessionInformationW(None, session, WTSConnectState, &mut state, &mut size) }
        .map_err(|_| unavailable())?;
    let active = !state.is_null()
        && size as usize >= size_of::<i32>()
        && unsafe { state.0.cast::<i32>().read_unaligned() } == WTSActive.0;
    unsafe { WTSFreeMemory(state.0.cast()) };
    if !active {
        return Err(unavailable());
    }
    let station = unsafe { GetProcessWindowStation() }.map_err(|_| unavailable())?;
    let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.map_err(|_| unavailable())?;
    let input = unsafe { OpenInputDesktop(Default::default(), false, DESKTOP_READOBJECTS) }
        .map_err(|_| unavailable())?;
    let interactive = named_object(HANDLE(station.0), "WinSta0")
        && named_object(HANDLE(current.0), "Default")
        && named_object(HANDLE(input.0), "Default");
    let _ = unsafe { CloseDesktop(input) };
    if !interactive {
        return Err(unavailable());
    }
    // Foreground and hit HWNDs are taken directly from User32 on this
    // desktop. Do not require opening another thread's desktop object:
    // Windows denies that query for the Start/Search AppContainer even
    // while its visible window receives input on the Default desktop.
    for &window in windows {
        let mut process = 0;
        let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
        let mut owner_session = 0;
        if thread == 0
            || process == 0
            || unsafe { ProcessIdToSessionId(process, &mut owner_session) }.is_err()
            || owner_session != session
        {
            return Err(unavailable());
        }
    }
    Ok(())
}
