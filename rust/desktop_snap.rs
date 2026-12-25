//! The Explorer XAML class is shared with other flyouts. Only a transition
//! observed immediately after our own WIN+Z establishes a return target.
use super::*;
use std::{sync::Mutex, time::Instant};

#[derive(Clone, Copy)]
struct Link {
    source: usize,
    app: (u32, u32),
    popup: usize,
    host: (u32, u32),
    opened: Instant,
    last: u32,
}
static ACTIVE: Mutex<Option<Link>> = Mutex::new(None);

fn last_input() -> Option<u32> {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetLastInputInfo(&mut info) }
        .as_bool()
        .then_some(info.dwTime)
}
fn explorer_popup(hwnd: HWND) -> bool {
    !hwnd.is_invalid()
        && unsafe { IsWindowVisible(hwnd).as_bool() }
        && !cloaked(hwnd)
        && shell::surface(&shell::class(hwnd), pid(hwnd)) == Some(shell::Surface::ExplorerFlyout)
}
pub(super) fn observe(window: HWND, identity: (u32, u32)) -> Option<String> {
    *ACTIVE.lock().unwrap() = None;
    let opened = Instant::now();
    if !wait_until(Duration::from_millis(650), || {
        let current = unsafe { GetForegroundWindow() };
        current != window && explorer_popup(current)
    }) {
        return None;
    }
    let popup = unsafe { GetForegroundWindow() };
    if !explorer_popup(popup) || window_identity(window).ok() != Some(identity) {
        return None;
    }
    shell::require_input_desktop(&[popup, window]).ok()?;
    let link = Link {
        source: window.0 as usize,
        app: identity,
        popup: popup.0 as usize,
        host: window_identity(popup).ok()?,
        opened,
        last: last_input()?,
    };
    *ACTIVE.lock().unwrap() = Some(link);
    Some(hex(popup))
}

fn current(popup: HWND) -> Option<Link> {
    let link = (*ACTIVE.lock().unwrap())?;
    (link.popup == popup.0 as usize
        && link.opened.elapsed() < Duration::from_secs(30)
        && unsafe { GetForegroundWindow() } == popup
        && window_identity(popup).ok() == Some(link.host)
        && window_identity(HWND(link.source as _)).ok() == Some(link.app)
        && explorer_popup(popup))
    .then_some(link)
}
pub(super) fn active(popup: HWND) -> bool {
    current(popup).is_some()
}

pub(super) fn recover(window: HWND, legacy: Option<&holds::Legacy>) -> ToolResult<bool> {
    let popup = unsafe { GetForegroundWindow() };
    let Some(link) = current(popup) else {
        return Ok(false);
    };
    if window == popup {
        return Ok(false);
    }
    let mismatch = || {
        ToolError::new(
            "WINDOW_FOCUS_FAILED",
            "Snap target or input changed. Inspect window_list and address the foreground flyout explicitly.",
        )
    };
    if link.source != window.0 as usize
        || !unsafe { IsWindowVisible(window).as_bool() && IsWindowEnabled(window).as_bool() }
        || unsafe { GetAncestor(window, GA_ROOT) } != window
        || cloaked(window)
    {
        return Err(mismatch());
    }
    let _exclusive = if let Some(input) = legacy {
        input.check()?;
        None
    } else {
        Some(holds::reserve_escape()?)
    };
    shell::require_input_desktop(&[popup, window])?;
    if (1..=254).any(|key| unsafe { GetAsyncKeyState(key) } < 0)
        || current(popup).is_none()
        || last_input() != Some(link.last)
        || unsafe { GetForegroundWindow() } != popup
    {
        return Err(mismatch());
    }
    *ACTIVE.lock().unwrap() = None;
    send_input(
        &[
            key_event(VK_ESCAPE.0, 0, KEYBD_EVENT_FLAGS(0)),
            key_event(VK_ESCAPE.0, 0, KEYEVENTF_KEYUP),
        ],
        "UI_KEYBOARD_INPUT_FAILED",
    )?;
    if !wait_until(Duration::from_millis(800), || {
        let f = unsafe { GetForegroundWindow() };
        !f.is_invalid() && f != popup
    }) || window_identity(window).ok() != Some(link.app)
        || require_foreground(window).is_err()
    {
        return Err(mismatch());
    }
    Ok(true)
}
