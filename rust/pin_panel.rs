use super::*;
#[cfg(test)]
use std::cell::Cell;
use std::thread;
use windows::core::HSTRING;
#[cfg(test)]
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{Input::KeyboardAndMouse::EnableWindow, WindowsAndMessaging::*},
    },
    core::w,
};

#[cfg(test)]
thread_local! {static CLICK:Cell<usize>=const{Cell::new(0)};}
#[cfg(test)]
unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND => {
                CLICK.set(wp.0 & 0xffff);
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
#[cfg(test)]
struct View {
    hwnd: HWND,
    status: HWND,
    code: HWND,
    copy: HWND,
    notice: HWND,
}
#[cfg(test)]
impl View {
    fn new() -> Result<Self> {
        unsafe {
            let module: HINSTANCE = GetModuleHandleW(None)?.into();
            let class = w!("AgentBridge.PinPanel");
            let desc = WNDCLASSW {
                hInstance: module,
                lpszClassName: class,
                lpfnWndProc: Some(procedure),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH(16usize as *mut _),
                ..Default::default()
            };
            ensure!(RegisterClassW(&desc) != 0, "PIN panel class failed");
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                w!("AgentBridge | ChatGPT PIN"),
                WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                520,
                257,
                None,
                None,
                Some(module),
                None,
            )?;
            SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)?;
            let child = |id: usize, text, x, y, width, height| {
                let button = id == 1 || id == 2 || id == 3;
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    if button { w!("BUTTON") } else { w!("STATIC") },
                    text,
                    WS_CHILD | WS_VISIBLE | if button { WS_TABSTOP } else { WINDOW_STYLE(0) },
                    x,
                    y,
                    width,
                    height,
                    Some(hwnd),
                    Some(HMENU(id as *mut _)),
                    Some(module),
                    None,
                )
            };
            let status = child(4, w!("Waiting for ChatGPT"), 16, 14, 464, 26)?;
            let code = child(5, w!("--------"), 18, 56, 104, 27)?;
            let copy = child(1, w!("Copy PIN"), 126, 45, 120, 38)?;
            let _ = EnableWindow(copy, false);
            child(2, w!("Deny request"), 265, 45, 190, 38)?;
            child(
                6,
                w!(
                    "Match the request ID before sharing the PIN.\nDesktop control and screenshots for up to 30 days."
                ),
                16,
                94,
                470,
                45,
            )?;
            child(3, w!("Revoke all PIN sessions"), 16, 154, 230, 38)?;
            let notice = child(7, w!(""), 264, 163, 222, 35)?;
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            Ok(Self {
                hwnd,
                status,
                code,
                copy,
                notice,
            })
        }
    }
    fn paint(
        &self,
        service: &Service,
        click: usize,
        copy: impl FnOnce(&str) -> bool,
    ) -> Result<()> {
        let note = |s: &str| unsafe { SetWindowTextW(self.notice, &HSTRING::from(s)) };
        if click == 3 {
            note(if service.revoke_all().is_ok() {
                "Sessions revoked"
            } else {
                "Revocation failed"
            })?;
        }
        let mut r = service.state.lock().unwrap();
        if click == 2 || r.pending.as_ref().is_some_and(|p| p.end <= Instant::now()) {
            r.pending = None;
            note("Request closed")?;
        }
        unsafe {
            if let Some(p) = r.pending.as_ref() {
                let seconds = p.end.saturating_duration_since(Instant::now()).as_secs() + 1;
                SetWindowTextW(
                    self.status,
                    &HSTRING::from(format!(
                        "Request {}    |    {} s remaining",
                        &p.nonce[..8],
                        seconds
                    )),
                )?;
                SetWindowTextW(self.code, &HSTRING::from(p.pin.as_str()))?;
                let _ = EnableWindow(self.copy, true);
                if click == 1 {
                    note(if copy(&p.pin) {
                        "PIN copied"
                    } else {
                        "Copy failed"
                    })?;
                }
            } else {
                SetWindowTextW(
                    self.status,
                    &HSTRING::from(format!(
                        "Waiting for ChatGPT   |   {} sessions",
                        r.vault.sessions.iter().filter(|f| f.until > now()).count()
                    )),
                )?;
                SetWindowTextW(self.code, w!("--------"))?;
                let _ = EnableWindow(self.copy, false);
            }
        }
        Ok(())
    }
}
#[cfg(test)]
impl Drop for View {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
fn pipe_name(release: bool, gui: u32, server: u32) -> String {
    if release {
        format!(r"\\.\pipe\AgentBridgePinPanel-Release-{gui}-{server}")
    } else {
        r"\\.\pipe\AgentBridgePinPanel".into()
    }
}

#[test]
fn panel_isolation() {
    assert_ne!(pipe_name(false, 1, 2), pipe_name(true, 1, 2));
    assert_ne!(pipe_name(true, 1, 2), pipe_name(true, 1, 3));
    assert_ne!(pipe_name(true, 1, 2), pipe_name(true, 3, 2));
}

fn status_json(service: &Service, include_pin: bool) -> Value {
    let mut r = service.state.lock().unwrap();
    if r.pending.as_ref().is_some_and(|p| p.end <= Instant::now()) {
        r.pending = None;
    }
    let sessions = r.vault.sessions.iter().filter(|f| f.until > now()).count();
    if let Some(p) = r.pending.as_ref() {
        let remaining = p.end.saturating_duration_since(Instant::now()).as_secs() + 1;
        let mut obj = json!({
            "pending": true,
            "tag": &p.nonce[..8],
            "client": client_label(&p.redirect),
            "remainingSecs": remaining,
            "sessions": sessions
        });
        if include_pin {
            obj["pin"] = json!(p.pin.as_str());
        }
        obj
    } else {
        json!({
            "pending": false,
            "tag": Value::Null,
            "remainingSecs": 0,
            "sessions": sessions,
            "pin": Value::Null
        })
    }
}

fn handle_ipc_line(service: &Service, line: &str) -> Value {
    let Ok(req) = serde_json::from_str::<Value>(line) else {
        return json!({"error": "invalid_request"});
    };
    match req.get("cmd").and_then(Value::as_str) {
        Some("status") => status_json(service, false),
        Some("get_pin") => status_json(service, true),
        Some("deny") => {
            service.state.lock().unwrap().pending = None;
            status_json(service, false)
        }
        Some("revoke_all") => match service.revoke_all() {
            Ok(()) => status_json(service, false),
            Err(_) => json!({"error": "revoke_failed"}),
        },
        _ => json!({"error": "unknown_command"}),
    }
}

pub(crate) fn ipc_call(cmd: &str) -> Result<Value> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::windows::io::AsRawHandle;
    let server = crate::control_center::PIN_SERVER_PID.load(std::sync::atomic::Ordering::Acquire);
    let release = !cfg!(debug_assertions) || crate::control_center::rust_data().join("setup/pin-only").exists();
    ensure!(!release || server != 0, "Dịch vụ OAuth PIN chưa chạy");
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(pipe_name(release, std::process::id(), server))
        .context("Dịch vụ OAuth PIN chưa chạy")?;
    if release {
        let mut pid = 0;
        unsafe {
            windows::Win32::System::Pipes::GetNamedPipeServerProcessId(
                windows::Win32::Foundation::HANDLE(file.as_raw_handle()),
                &mut pid,
            )?;
        }
        ensure!(pid == server, "Unexpected PIN server");
    }
    let payload = format!("{}\n", json!({ "cmd": cmd }));
    file.write_all(payload.as_bytes())?;
    file.flush()?;
    let mut line = String::new();
    BufReader::new(file).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

pub(super) fn start(service: Arc<Service>) -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
    use windows::Win32::System::Pipes::*;
    let release = !cfg!(debug_assertions) || service.gateway.auth.is_none();
    let gui = if release {
        let pid: u32 = std::env::var("AGENTBRIDGE_PIN_GUI_PID")?.parse()?;
        ensure!(pid != 0, "Missing PIN supervisor");
        pid
    } else {
        0
    };
    let name = HSTRING::from(pipe_name(release, gui, std::process::id()));
    let mut file = {
        let handle = unsafe {
            CreateNamedPipeW(
                &name,
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                4096,
                4096,
                0,
                None,
            )
        };
        ensure!(!handle.is_invalid(), "Cannot create exclusive PIN pipe");
        unsafe { fs::File::from_raw_handle(handle.0) }
    };
    thread::Builder::new()
        .name("pin-ipc".into())
        .spawn(move || {
            loop {
                let handle = windows::Win32::Foundation::HANDLE(file.as_raw_handle());
                let connected = unsafe { ConnectNamedPipe(handle, None) }.is_ok()
                    || unsafe { windows::Win32::Foundation::GetLastError() }
                        == windows::Win32::Foundation::ERROR_PIPE_CONNECTED;
                if !connected {
                    let _ = unsafe { DisconnectNamedPipe(handle) };
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
                if release {
                    let mut pid = 0;
                    if unsafe { GetNamedPipeClientProcessId(handle, &mut pid) }.is_err()
                        || pid != gui
                    {
                        let _ = unsafe { DisconnectNamedPipe(handle) };
                        continue;
                    }
                }
                let mut line = String::new();
                if BufReader::new(&file).read_line(&mut line).is_ok() && line.len() <= 2048 {
                    let reply = handle_ipc_line(&service, &line);
                    let out = format!("{reply}\n");
                    let _ = file.write_all(out.as_bytes());
                    let _ =
                        unsafe { windows::Win32::Storage::FileSystem::FlushFileBuffers(handle) };
                }
                let _ = unsafe { DisconnectNamedPipe(handle) };
            }
        })?;
    Ok(())
}

#[cfg(test)]
pub(super) fn exercise(service: &Service) -> Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    let view = View::new()?;
    view.paint(service, 0, |_| panic!("unexpected copy"))?;
    let mut copied = false;
    unsafe {
        ensure!(IsWindowEnabled(view.copy).as_bool(), "Copy PIN disabled");
        let mut code = [0u16; 16];
        let len = GetWindowTextW(view.code, &mut code) as usize;
        ensure!(len == 8, "PIN length");
        let mut a = Default::default();
        let mut b = Default::default();
        GetWindowRect(view.code, &mut a)?;
        GetWindowRect(view.copy, &mut b)?;
        ensure!(
            a.right <= b.left && a.top < b.bottom && b.top < a.bottom,
            "PIN/button layout"
        );
        SendMessageW(view.copy, BM_CLICK, None, None);
        view.paint(service, CLICK.replace(0), |pin| {
            copied = pin == String::from_utf16_lossy(&code[..len]);
            copied
        })?;
        ensure!(copied, "Copy PIN did not deliver the displayed code");
        view.paint(service, 2, |_| false)?;
        ensure!(
            !IsWindowEnabled(view.copy).as_bool(),
            "Copy PIN still enabled"
        );
    }
    Ok(())
}
