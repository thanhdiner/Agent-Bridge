use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    mem::size_of,
    path::PathBuf,
    sync::mpsc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::json;
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
            Gdi::*,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::*,
            HiDpi::{GetDpiForSystem, GetDpiForWindow},
            Input::KeyboardAndMouse::EnableWindow,
            Shell::{
                DefSubclassProc, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
                NOTIFYICONDATAW, RemoveWindowSubclass, SetWindowSubclass, Shell_NotifyIconW,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, PWSTR, w},
};

use crate::{
    control_center as backend, external,
    files::Workspaces,
    gui_data::{self, Catalog, Row, Source, ToolGroup},
    gui_handoff::{self, Handoff, HostActivation, Launch, Listener},
    gui_pages::{self, Page, Pages},
};

const TITLE: PCWSTR = w!("AgentBridge Rust");
const CLASS: PCWSTR = w!("AgentBridgeRustControlCenterV3");
const APP_ICON: PCWSTR = PCWSTR(1usize as *const u16);
const MODE: u16 = 101;
const CAPTURE_MODE: u16 = 124;
const URL: u16 = 102;
const REFRESH: u16 = 103;
const SEARCH: u16 = 104;
const FILTER: u16 = 105;
const COPY: u16 = 106;
const DESKTOP: u16 = 108;
const CATALOG_LIST: u16 = 107;
const TOOL_ACTION: u16 = 110;
const EXPAND_GROUPS: u16 = 114;
const COLLAPSE_GROUPS: u16 = 115;
const COMMAND: u32 = WM_APP + 1;
const TRAY: u32 = WM_APP + 2;
const RESTORE: u32 = WM_APP + 3;
const HOST_HANDOFF: u32 = WM_APP + 4;
const PAIRING_COMPLETED: u32 = WM_APP + 5;
const HIDE: u16 = 118;
const EXTERNAL_SELECT: u16 = 120;
const EXTERNAL_TOGGLE: u16 = 121;
const EXTERNAL_DISCOVER: u16 = 122;
const SETUP: u16 = 123;
const TRAY_OPEN: usize = 1;
const TRAY_EXIT: usize = 2;
const LOADING_TIMER: usize = 1;
const EXTERNAL_TIMER: usize = 3;
const SHARED_HOST_TIMER: usize = 4;

const INK: COLORREF = COLORREF(0xf4f4f4);
const SUBTLE: COLORREF = COLORREF(0xbdbdbd);
const BACKGROUND: COLORREF = COLORREF(0x121212);
const SIDEBAR: COLORREF = COLORREF(0x1a1a1a);
const FIELD_BACKGROUND: COLORREF = COLORREF(0x202020);
const ACCENT: COLORREF = COLORREF(0x207cf4);
const DIVIDER: COLORREF = COLORREF(0x303030);
const POSITIVE: COLORREF = COLORREF(0xc4e8a3);
const POSITIVE_BG: COLORREF = COLORREF(0x393721);
pub const SIDEBAR_WIDTH: i32 = 194;
pub const CONTENT_LEFT: i32 = SIDEBAR_WIDTH + 24;
pub const CONTENT_PADDING: i32 = 24;
pub const OVERVIEW_GATEWAY_Y: i32 = 310;
pub const OVERVIEW_TUNNEL_Y: i32 = 351;
pub const OVERVIEW_VALUE_OFFSET: i32 = 148;
pub const BUTTON_STYLE: u32 = BS_OWNERDRAW as u32;
pub const COMBO_STYLE: u32 =
    CBS_DROPDOWNLIST as u32 | CBS_OWNERDRAWFIXED as u32 | CBS_HASSTRINGS as u32 | WS_VSCROLL.0;

thread_local! {
    static VIEW: RefCell<Option<View>> = const { RefCell::new(None) };
    static ACTIVE_PAGE: Cell<Page> = const { Cell::new(Page::Overview) };
}

pub fn notify_pairing_completed() {
    if let Ok(window) = unsafe { FindWindowW(CLASS, None) } {
        let _ = unsafe { PostMessageW(Some(window), PAIRING_COMPLETED, WPARAM(0), LPARAM(0)) };
    }
}

pub fn run(
    endpoint: String,
    config_path: PathBuf,
    mcp_mode: crate::McpMode,
    desktop: bool,
    hidden: bool,
    host_shared: bool,
) -> Result<()> {
    crate::desktop::enable_physical_coordinates();
    let handoff = Handoff::new(&backend::rust_data().join("instance-locks/control-center.lock"))?;
    let requested = host_shared
        .then(|| gui_handoff::origin(&endpoint))
        .transpose()?;
    let _instance = match handoff.launch(requested.as_ref())? {
        Launch::Owner(lock) => lock,
        Launch::Existing | Launch::Forwarded => {
            restore_existing(hidden)?;
            return Ok(());
        }
    };
    unsafe {
        let dev_isolated = {
            #[cfg(debug_assertions)]
            {
                std::env::var_os("AGENTBRIDGE_DEV_DATA_DIR").is_some_and(|v| !v.is_empty())
            }
            #[cfg(not(debug_assertions))]
            {
                false
            }
        };
        if !dev_isolated && let Ok(existing) = FindWindowW(CLASS, None) {
            ensure!(
                !host_shared,
                "An older AgentBridge GUI is running without Shared host handoff"
            );
            if !hidden {
                PostMessageW(Some(existing), RESTORE, WPARAM(0), LPARAM(0))?;
            }
            return Ok(());
        }
        let shared_host = requested
            .as_ref()
            .map(|origin| backend::SharedHost::start(origin.as_str()))
            .transpose()?;
        let control_types = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES,
        };
        ensure!(
            InitCommonControlsEx(&control_types).as_bool(),
            "Cannot initialize Windows controls"
        );
        let module: HINSTANCE = GetModuleHandleW(None)?.into();
        let icon =
            LoadIconW(Some(module), APP_ICON).or_else(|_| LoadIconW(None, IDI_APPLICATION))?;
        let class = WNDCLASSW {
            hInstance: module,
            lpszClassName: CLASS,
            lpfnWndProc: Some(window_proc),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: icon,
            ..Default::default()
        };
        ensure!(
            RegisterClassW(&class) != 0,
            "Cannot register AgentBridge window"
        );
        let dpi = GetDpiForSystem().max(96) as i32;
        let window = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS,
            TITLE,
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            scale(1080, dpi),
            scale(740, dpi),
            None,
            None,
            Some(module),
            None,
        )?;
        let dark = 1i32;
        let _ = DwmSetWindowAttribute(
            window,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            size_of::<i32>() as u32,
        );
        let mut view = match View::new(
            window,
            module,
            icon,
            &endpoint,
            config_path,
            mcp_mode,
            desktop,
        ) {
            Ok(view) => view,
            Err(error) => {
                let _ = DestroyWindow(window);
                return Err(error);
            }
        };
        let wake_window = window.0 as usize;
        view.host_handoff = Some(
            match handoff.listen(move || {
                PostMessageW(
                    Some(HWND(wake_window as *mut _)),
                    HOST_HANDOFF,
                    WPARAM(0),
                    LPARAM(0),
                )
                .is_ok()
            }) {
                Ok(listener) => listener,
                Err(error) => {
                    let _ = DestroyWindow(window);
                    return Err(error);
                }
            },
        );
        if let (Some(origin), Some(host)) = (requested, shared_host)
            && let Err(error) = view.activate_host(origin, |_| Ok(host))
        {
            let _ = DestroyWindow(window);
            return Err(error);
        }
        let show_window = !hidden || view.tray.is_none();
        VIEW.with(|slot| *slot.borrow_mut() = Some(view));
        let result = (|| {
            if show_window {
                let _ = ShowWindow(window, SW_SHOWNORMAL);
                // A hidden startup console must not hide the application window.
                SetWindowPos(
                    window,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_SHOWWINDOW,
                )?;
            }
            let start_nav = {
                #[cfg(debug_assertions)]
                {
                    if std::env::var("AGENTBRIDGE_START_PAGE").as_deref() == Ok("settings") {
                        gui_pages::NAV + 5
                    } else {
                        gui_pages::NAV
                    }
                }
                #[cfg(not(debug_assertions))]
                {
                    gui_pages::NAV
                }
            };
            let _ = PostMessageW(Some(window), COMMAND, WPARAM(start_nav as usize), LPARAM(0));

            let mut message = MSG::default();
            loop {
                match GetMessageW(&mut message, None, 0, 0).0 {
                    0 => break Ok(()),
                    -1 => bail!("Windows message loop stopped unexpectedly"),
                    _ if IsDialogMessageW(window, &message).as_bool() => {}
                    _ => {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
            }
        })();
        VIEW.with(|slot| slot.borrow_mut().take());
        result
    }
}

fn restore_existing(hidden: bool) -> Result<()> {
    if !hidden {
        for _ in 0..20 {
            if let Ok(existing) = unsafe { FindWindowW(CLASS, None) } {
                unsafe { PostMessageW(Some(existing), RESTORE, WPARAM(0), LPARAM(0))? };
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    Ok(())
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Child controls can send synchronous messages while the parent lays out or repaints.
    // Post user actions so callbacks never recursively mutate the view.
    match message {
        WM_COMMAND if lparam.0 != 0 => {
            let id = wparam.0 as u16;
            let reason = (wparam.0 >> 16) as u32;
            if ((matches!(
                id,
                REFRESH
                    | COPY
                    | HIDE
                    | EXPAND_GROUPS
                    | COLLAPSE_GROUPS
                    | EXTERNAL_TOGGLE
                    | EXTERNAL_DISCOVER
                    | SETUP
            ) || (TOOL_ACTION..TOOL_ACTION + 4).contains(&id)
                || (gui_pages::NAV..gui_pages::NAV + 6).contains(&id)
                || (gui_pages::ACTION..gui_pages::ACTION + gui_pages::ACTION_COUNT).contains(&id))
                && reason == BN_CLICKED)
                || (matches!(
                    id,
                    MODE | CAPTURE_MODE | FILTER | EXTERNAL_SELECT | gui_pages::DEVICE_SELECT
                ) && reason == CBN_SELCHANGE)
                || (id == SEARCH && reason == EN_CHANGE)
            {
                let _ =
                    unsafe { PostMessageW(Some(window), COMMAND, WPARAM(id as usize), LPARAM(0)) };
            }
            LRESULT(0)
        }
        WM_NOTIFY if lparam.0 != 0 && wparam.0 == gui_pages::TABLE as usize => {
            let header = unsafe { &*(lparam.0 as *const NMHDR) };
            if header.code == LVN_ITEMCHANGED {
                let item = unsafe { &*(lparam.0 as *const NMLISTVIEW) };
                if item.uNewState & LVIS_SELECTED.0 != 0 && item.uOldState & LVIS_SELECTED.0 == 0 {
                    let _ = unsafe {
                        PostMessageW(
                            Some(window),
                            COMMAND,
                            WPARAM(gui_pages::TABLE_SELECT as usize),
                            LPARAM(0),
                        )
                    };
                }
            }
            LRESULT(0)
        }
        WM_NOTIFY if lparam.0 != 0 && wparam.0 == CATALOG_LIST as usize => {
            let notification = unsafe { &*(lparam.0 as *const NMHDR) };
            if notification.code == NM_CUSTOMDRAW {
                let item = unsafe { &*(lparam.0 as *const NMCUSTOMDRAW) };
                match item.dwDrawStage {
                    CDDS_PREPAINT => return LRESULT(CDRF_NOTIFYPOSTPAINT as isize),
                    CDDS_POSTPAINT => {
                        draw_group_headers(notification.hwndFrom, item.hdc);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_NOTIFY
            if lparam.0 != 0
                && matches!(wparam.0 as u16, DESKTOP | gui_pages::WORKSPACE_WRITABLE) =>
        {
            let notification = unsafe { &*(lparam.0 as *const NMHDR) };
            if notification.code == NM_CUSTOMDRAW {
                let item = unsafe { &*(lparam.0 as *const NMCUSTOMDRAW) };
                if item.dwDrawStage == CDDS_PREPAINT {
                    draw_checkbox(item);
                    return LRESULT(CDRF_SKIPDEFAULT as isize);
                }
            }
            LRESULT(0)
        }
        WM_DRAWITEM if lparam.0 != 0 => {
            let item = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
            if item.CtlType == ODT_BUTTON || item.CtlType == ODT_COMBOBOX {
                draw_item(window, item);
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORBTN => {
            let surface = HDC(wparam.0 as *mut _);
            let background = if message == WM_CTLCOLORSTATIC || message == WM_CTLCOLORBTN {
                BACKGROUND
            } else {
                FIELD_BACKGROUND
            };
            unsafe {
                SetTextColor(surface, INK);
                SetBkColor(surface, background);
                SetDCBrushColor(surface, background);
                LRESULT(GetStockObject(DC_BRUSH).0 as isize)
            }
        }
        COMMAND => {
            update(|view| view.command(wparam.0 as u16));
            LRESULT(0)
        }
        PAIRING_COMPLETED => {
            update(|view| {
                let endpoint = read(view.controls.endpoint);
                view.pages
                    .start_paired_worker(endpoint.trim(), view.startup_desktop);
                if view.pages.page == Page::Overview {
                    view.pages.refresh_overview(endpoint.trim());
                    view.repaint();
                }
            });
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == LOADING_TIMER => {
            update(View::poll_gateway);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == EXTERNAL_TIMER => {
            update(View::poll_external);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == SHARED_HOST_TIMER => {
            update(|view| {
                view.pages.poll_pin();
                if let Some(host) = view.shared_host.host_mut() {
                    if let Err(error) = host.keep_running() {
                        view.notice = error.to_string();
                    }
                    if host.is_setup_managed() {
                        view.pages.refresh_setup_worker(host.endpoint());
                    }
                }
            });
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == gui_pages::TIMER => {
            update(|view| {
                if view.pages.poll() {
                    view.repaint();
                }
            });
            LRESULT(0)
        }
        WM_SIZE => {
            update(View::layout);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let rect = unsafe { &*(lparam.0 as *const RECT) };
            update(|view| {
                view.dpi = wparam.0 as u16 as i32;
                view.set_fonts();
            });
            let _ = unsafe {
                SetWindowPos(
                    window,
                    None,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            };
            update(View::layout);
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let limits = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            let dpi = unsafe { GetDpiForWindow(window) }.max(96) as i32;
            limits.ptMinTrackSize.x = scale(960, dpi);
            limits.ptMinTrackSize.y = scale(640, dpi);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut area = PAINTSTRUCT::default();
            let surface = unsafe { BeginPaint(window, &mut area) };
            update(|view| view.paint(surface));
            let _ = unsafe { EndPaint(window, &area) };
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        RESTORE => {
            restore(window);
            LRESULT(0)
        }
        HOST_HANDOFF => {
            update(View::accept_host_handoff);
            LRESULT(0)
        }
        TRAY if lparam.0 as u32 == WM_LBUTTONDBLCLK => {
            restore(window);
            LRESULT(0)
        }
        TRAY if lparam.0 as u32 == WM_RBUTTONUP => {
            tray_menu(window);
            LRESULT(0)
        }
        WM_CLOSE => {
            let mut hidden = false;
            update(|view| {
                if view.tray.is_some() {
                    visible(view.window, false);
                    hidden = true;
                }
            });
            if !hidden {
                let _ = unsafe { DestroyWindow(window) };
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            update(|view| {
                view.host_handoff.take();
                view.tray.take();
            });
            unsafe {
                let _ = KillTimer(Some(window), LOADING_TIMER);
                let _ = KillTimer(Some(window), EXTERNAL_TIMER);
                let _ = KillTimer(Some(window), SHARED_HOST_TIMER);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

fn update(action: impl FnOnce(&mut View)) {
    VIEW.with(|slot| {
        if let Ok(mut slot) = slot.try_borrow_mut()
            && let Some(view) = slot.as_mut()
        {
            action(view);
        }
    });
}

struct Controls {
    mode: HWND,
    capture: HWND,
    capture_label: HWND,
    endpoint_label: HWND,
    endpoint: HWND,
    refresh: HWND,
    external_label: HWND,
    external_select: HWND,
    external_toggle: HWND,
    external_discover: HWND,
    external_status: HWND,
    search_label: HWND,
    search: HWND,
    filter: HWND,
    expand_groups: HWND,
    collapse_groups: HWND,
    table: HWND,
    copy: HWND,
    desktop: HWND,
    assignments: Vec<HWND>,
    hide: HWND,
    setup: HWND,
}

struct RenderedTool {
    name: String,
    group: usize,
}

type ExternalDiscovery = Result<Vec<external::Catalog>>;

#[derive(Default)]
struct ToolList {
    items: Vec<RenderedTool>,
    groups: Vec<ToolGroup>,
    expanded: BTreeSet<(Source, ToolGroup)>,
    mode: Source,
    searching: bool,
}

impl ToolList {
    fn remember_groups(&mut self, table: HWND) {
        if self.searching {
            return;
        }
        for (id, group) in self.groups.iter().enumerate() {
            let key = (self.mode, group.clone());
            if group_is_open(table, id) {
                self.expanded.insert(key);
            } else {
                self.expanded.remove(&key);
            }
        }
    }

    fn set_groups_open(&self, table: HWND, open: bool) {
        for id in 0..self.groups.len() {
            set_group_open(table, id, open);
        }
        if !open {
            send(table, WM_VSCROLL, SB_TOP.0 as usize, 0);
        }
    }
}

struct View {
    window: HWND,
    icon: HICON,
    controls: Controls,
    pages: Pages,
    dpi: i32,
    fonts: Fonts,
    mode: Source,
    gateway: Catalog,
    native: Catalog,
    pending: Option<mpsc::Receiver<Result<Catalog>>>,
    provider_names: Vec<String>,
    external_catalogs: BTreeMap<String, external::Catalog>,
    external_pending: Option<mpsc::Receiver<ExternalDiscovery>>,
    tool_list: ToolList,
    notice: String,
    draft: Option<BTreeMap<String, String>>,
    catalog_url: String,
    applying: bool,
    startup_gateway: String,
    tray: Option<Tray>,
    shared_host: HostActivation<backend::SharedHost>,
    host_handoff: Option<Listener>,
    startup_desktop: bool,
}

impl View {
    fn new(
        window: HWND,
        module: HINSTANCE,
        icon: HICON,
        endpoint: &str,
        config_path: PathBuf,
        mcp_mode: crate::McpMode,
        desktop: bool,
    ) -> Result<Self> {
        let child = |class, title, style, id| control(window, module, class, title, style, id);
        let controls = Controls {
            mode: child(w!("COMBOBOX"), "", COMBO_STYLE, MODE)?,
            capture: child(w!("COMBOBOX"), "", COMBO_STYLE, CAPTURE_MODE)?,
            capture_label: child(w!("STATIC"), "Chụp ảnh", 0, 0)?,
            endpoint_label: child(w!("STATIC"), "Địa chỉ Gateway", 0, 0)?,
            endpoint: child(
                w!("EDIT"),
                endpoint,
                ES_AUTOHSCROLL as u32 | WS_BORDER.0,
                URL,
            )?,
            refresh: child(w!("BUTTON"), "Làm mới", BUTTON_STYLE, REFRESH)?,
            external_label: child(w!("STATIC"), "Provider MCP", 0, 0)?,
            external_select: child(w!("COMBOBOX"), "", COMBO_STYLE, EXTERNAL_SELECT)?,
            external_toggle: child(w!("BUTTON"), "Bật", BUTTON_STYLE, EXTERNAL_TOGGLE)?,
            external_discover: child(w!("BUTTON"), "Dò công cụ", BUTTON_STYLE, EXTERNAL_DISCOVER)?,
            external_status: child(w!("STATIC"), "", 0, 0)?,
            search_label: child(w!("STATIC"), "Tìm công cụ", 0, 0)?,
            search: child(w!("EDIT"), "", ES_AUTOHSCROLL as u32 | WS_BORDER.0, SEARCH)?,
            filter: child(w!("COMBOBOX"), "", COMBO_STYLE, FILTER)?,
            expand_groups: child(w!("BUTTON"), "Mở tất cả", BUTTON_STYLE, EXPAND_GROUPS)?,
            collapse_groups: child(w!("BUTTON"), "Thu tất cả", BUTTON_STYLE, COLLAPSE_GROUPS)?,
            table: child(
                w!("SysListView32"),
                "",
                LVS_REPORT | LVS_SHOWSELALWAYS | WS_BORDER.0,
                CATALOG_LIST,
            )?,
            assignments: ["Chuyển sang A", "Chuyển sang B", "Tắt đã chọn", "Áp dụng"]
                .iter()
                .enumerate()
                .map(|(index, label)| {
                    child(
                        w!("BUTTON"),
                        *label,
                        BUTTON_STYLE,
                        TOOL_ACTION + index as u16,
                    )
                })
                .collect::<Result<_>>()?,
            hide: child(w!("BUTTON"), "Ẩn xuống khay", BUTTON_STYLE, HIDE)?,
            setup: child(w!("BUTTON"), "Thiết lập self-host", BUTTON_STYLE, SETUP)?,
            desktop: child(
                w!("BUTTON"),
                "Cho phép điều khiển desktop",
                BS_AUTOCHECKBOX as u32,
                DESKTOP,
            )?,
            copy: child(w!("BUTTON"), "Lưu và sao chép MCP", BUTTON_STYLE, COPY)?,
        };
        init_capture_choice(controls.capture);
        for label in ["Gateway", "Rust cục bộ"] {
            send_text(controls.mode, CB_ADDSTRING, 0, label);
        }
        for label in [
            "Tất cả công cụ",
            "Đang bật",
            "Kết nối A",
            "Kết nối B",
            "Android",
            "Đang tắt",
        ] {
            send_text(controls.filter, CB_ADDSTRING, 0, label);
        }
        let mode = if mcp_mode == crate::McpMode::Compat {
            Source::Gateway
        } else {
            Source::Native
        };
        send(
            controls.mode,
            CB_SETCURSEL,
            usize::from(mode == Source::Native),
            0,
        );
        send(controls.desktop, BM_SETCHECK, usize::from(desktop), 0);
        send(controls.filter, CB_SETCURSEL, 0, 0);
        send(controls.endpoint, EM_SETLIMITTEXT, 2048, 0);
        send(controls.search, EM_SETLIMITTEXT, 256, 0);
        send(controls.endpoint, EM_SETMARGINS, 3, 0x0008_0008);
        send(controls.search, EM_SETMARGINS, 3, 0x0008_0008);
        send(
            controls.table,
            LVM_SETEXTENDEDLISTVIEWSTYLE,
            0,
            (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as isize,
        );
        theme_list(controls.table);
        for (index, title) in ["Công cụ", "Nguồn", "Kết nối", "Trạng thái"]
            .into_iter()
            .enumerate()
        {
            let mut label = utf16(title);
            let column = LVCOLUMNW {
                mask: LVCF_TEXT | LVCF_WIDTH,
                pszText: PWSTR(label.as_mut_ptr()),
                cx: 100,
                ..Default::default()
            };
            send(controls.table, LVM_INSERTCOLUMNW, index, ptr(&column));
        }

        let dpi = unsafe { GetDpiForWindow(window) }.max(96) as i32;
        let mut view = Self {
            window,
            icon,
            controls,
            pages: Pages::new(window, module, config_path)?,
            dpi,
            fonts: Fonts::new(dpi),
            mode,
            gateway: Catalog::default(),
            native: Catalog::native(),
            pending: None,
            provider_names: Vec::new(),
            external_catalogs: BTreeMap::new(),
            external_pending: None,
            tool_list: ToolList::default(),
            notice: String::new(),
            draft: None,
            catalog_url: String::new(),
            applying: false,
            startup_gateway: endpoint.trim().to_owned(),
            tray: Tray::new(window, icon),
            shared_host: HostActivation::default(),
            host_handoff: None,
            startup_desktop: desktop,
        };
        view.apply_control_fonts();
        view.sync_external_choices();
        view.pages.start_paired_worker(endpoint, desktop);
        view.layout();
        Ok(view)
    }

    fn activate_host(
        &mut self,
        origin: url::Url,
        start: impl FnOnce(&url::Url) -> Result<backend::SharedHost>,
    ) -> Result<()> {
        let window = self.window;
        let activated = self.shared_host.activate(origin.clone(), |origin| {
            let host = start(origin)?;
            ensure!(
                unsafe { SetTimer(Some(window), SHARED_HOST_TIMER, 10_000, None) } != 0,
                "Cannot start Shared Gateway supervision timer"
            );
            Ok(host)
        })?;
        if activated {
            if gui_handoff::origin(&self.startup_gateway).ok().as_ref() != Some(&origin) {
                self.pages
                    .start_paired_worker(origin.as_str(), self.startup_desktop);
            }
            if let Some(host) = self.shared_host.host_mut()
                && let Err(error) = host.keep_running()
            {
                self.notice = error.to_string();
            }
        }
        Ok(())
    }

    fn accept_host_handoff(&mut self) {
        let Some(request) = self
            .host_handoff
            .as_ref()
            .and_then(|listener| listener.requests.try_recv().ok())
        else {
            return;
        };
        if request.reply.is_closed() {
            return;
        }
        let result = self.activate_host(request.origin, |origin| {
            backend::SharedHost::start(origin.as_str())
        });
        if let Err(error) = &result {
            self.notice = error.to_string();
            self.repaint();
        }
        let _ = request.reply.send(result.is_ok());
    }

    fn set_fonts(&mut self) {
        let previous = std::mem::replace(&mut self.fonts, Fonts::new(self.dpi));
        self.apply_control_fonts();
        drop(previous);
    }

    fn apply_control_fonts(&self) {
        let c = &self.controls;
        let size = self.fonts.normal.0.0 as usize;
        self.pages.font(size, self.dpi);
        for combo in [c.mode, c.capture, c.filter, c.external_select] {
            combo_height(combo, self.dpi);
        }
        for control in [
            c.mode,
            c.capture,
            c.capture_label,
            c.endpoint_label,
            c.endpoint,
            c.refresh,
            c.external_label,
            c.external_select,
            c.external_toggle,
            c.external_discover,
            c.external_status,
            c.search_label,
            c.search,
            c.filter,
            c.expand_groups,
            c.collapse_groups,
            c.table,
            c.copy,
            c.desktop,
            c.setup,
        ]
        .into_iter()
        .chain(c.assignments.iter().copied())
        {
            send(control, WM_SETFONT, size, 1);
        }
    }

    fn dimensions(&self) -> (i32, i32) {
        let mut rect = RECT::default();
        let _ = unsafe { GetClientRect(self.window, &mut rect) };
        (rect.right * 96 / self.dpi, rect.bottom * 96 / self.dpi)
    }

    fn layout(&mut self) {
        let (width, height) = self.dimensions();
        if width < 1 || height < 1 {
            return;
        }
        let content = width - CONTENT_LEFT - CONTENT_PADDING;
        self.pages.layout(content, height, self.dpi);
        let c = &self.controls;
        let tools = self.pages.page == Page::Tools;
        let overview = self.pages.page == Page::Overview;
        let gateway = self.mode == Source::Gateway;
        let addresses = overview || (tools && gateway);
        for control in [
            c.mode,
            c.capture,
            c.capture_label,
            c.search_label,
            c.search,
            c.table,
            c.copy,
            c.expand_groups,
            c.collapse_groups,
        ] {
            visible(control, tools);
        }
        visible(c.filter, tools && gateway);
        visible(c.desktop, tools && !gateway);
        for control in [
            c.external_label,
            c.external_select,
            c.external_toggle,
            c.external_discover,
            c.external_status,
        ] {
            visible(control, tools && !gateway);
        }
        visible(c.endpoint_label, addresses);
        for control in [c.endpoint, c.refresh] {
            visible(control, addresses);
            let _ = unsafe { EnableWindow(control, self.pending.is_none()) };
        }
        for control in &c.assignments {
            visible(*control, tools && gateway);
        }
        self.tool_buttons();
        self.update_external_controls();
        let dp = |value| scale(value, self.dpi);
        let position = |control, x, y, w, h| {
            let _ = unsafe { MoveWindow(control, dp(x), dp(y), dp(w), dp(h), false) };
        };
        let right = width - CONTENT_PADDING;
        visible(c.hide, self.tray.is_some());
        position(c.hide, 14, height - 51, SIDEBAR_WIDTH - 28, 32);
        position(c.setup, 14, height - 91, SIDEBAR_WIDTH - 28, 32);
        if overview {
            position(
                c.endpoint_label,
                CONTENT_LEFT + 17,
                OVERVIEW_GATEWAY_Y + 6,
                125,
                22,
            );
            position(
                c.endpoint,
                CONTENT_LEFT + OVERVIEW_VALUE_OFFSET,
                OVERVIEW_GATEWAY_Y,
                content - OVERVIEW_VALUE_OFFSET - 18,
                28,
            );
            position(c.refresh, right - 362, height - 51, 102, 32);
        } else if tools && gateway {
            position(c.endpoint_label, CONTENT_LEFT, 85, 128, 22);
            position(c.endpoint, CONTENT_LEFT + 132, 79, content - 242, 28);
            position(c.refresh, right - 100, 78, 100, 30);
        } else if tools {
            position(c.external_label, CONTENT_LEFT, 85, 102, 22);
            position(c.external_select, CONTENT_LEFT + 106, 79, 236, 220);
            position(c.external_toggle, CONTENT_LEFT + 350, 79, 78, 28);
            position(c.external_discover, CONTENT_LEFT + 436, 79, 104, 28);
            position(c.external_status, CONTENT_LEFT + 552, 85, content - 552, 22);
        }
        if tools {
            let search_top = 201;
            let groups_right = if gateway { right - 164 } else { right };
            position(c.mode, right - 152, 30, 152, 178);
            position(c.capture_label, right - 416, 35, 80, 23);
            position(c.capture, right - 332, 30, 164, 150);
            position(c.search_label, CONTENT_LEFT, search_top + 6, 102, 22);
            position(
                c.search,
                CONTENT_LEFT + 106,
                search_top,
                groups_right - CONTENT_LEFT - 106 - 172,
                28,
            );
            position(c.expand_groups, groups_right - 160, search_top, 76, 28);
            position(c.collapse_groups, groups_right - 76, search_top, 76, 28);
            position(c.filter, right - 152, search_top, 152, 224);
            let table_top = search_top + 40;
            position(
                c.table,
                CONTENT_LEFT,
                table_top,
                content,
                (height - 100 - table_top).max(1),
            );
            position(c.copy, right - 180, height - 51, 180, 32);
            position(c.desktop, CONTENT_LEFT, height - 86, 278, 28);
            for (index, control) in c.assignments.iter().enumerate() {
                position(
                    *control,
                    CONTENT_LEFT + index as i32 * 117,
                    height - 89,
                    109,
                    28,
                );
            }
            let column_width = content - 20;
            for (index, percent) in [45, 24, 13, 18].into_iter().enumerate() {
                send(
                    c.table,
                    LVM_SETCOLUMNWIDTH,
                    index,
                    dp(column_width * percent / 100) as isize,
                );
            }
        }
        let _ = unsafe {
            RedrawWindow(
                Some(self.window),
                None,
                None,
                RDW_INVALIDATE | RDW_ALLCHILDREN,
            )
        };
    }

    fn tool_buttons(&self) {
        let ready = self.gateway.assignments.is_some()
            && self.pending.is_none()
            && read(self.controls.endpoint).trim() == self.catalog_url
            && crate::compat::validate_url(&self.catalog_url)
                .is_ok_and(|url| backend::is_loopback(&url));
        for (index, control) in self.controls.assignments.iter().enumerate() {
            let enabled = ready && (index < 3 || self.draft.is_some());
            let _ = unsafe { EnableWindow(*control, enabled) };
        }
        let has_groups = !self.tool_list.groups.is_empty();
        for control in [self.controls.expand_groups, self.controls.collapse_groups] {
            let _ = unsafe { EnableWindow(control, has_groups) };
        }
        let shared = self.mode == Source::Gateway && self.gateway.shared;
        let _ = unsafe { EnableWindow(self.controls.filter, !shared) };
        send_text(
            self.controls.copy,
            WM_SETTEXT,
            0,
            if shared {
                "Sao chép URL MCP"
            } else {
                "Lưu và sao chép MCP"
            },
        );
    }

    fn current(&self) -> &Catalog {
        match self.mode {
            Source::Gateway => &self.gateway,
            Source::Native => &self.native,
        }
    }

    fn selected_provider(&self) -> Option<&str> {
        let selected = send(self.controls.external_select, CB_GETCURSEL, 0, 0);
        self.provider_names
            .get(usize::try_from(selected).ok()?)
            .map(String::as_str)
    }

    fn sync_external_choices(&mut self) {
        let selected = self.selected_provider().map(str::to_owned);
        let combo = self.controls.external_select;
        send(combo, CB_RESETCONTENT, 0, 0);
        self.provider_names.clear();
        if let Ok(config) = self.pages.config() {
            self.external_catalogs
                .retain(|name, _| config.external_mcp.enabled.contains(name));
            self.provider_names.extend(config.external_mcp.names());
            for name in &self.provider_names {
                let status = if config.external_mcp.enabled.contains(name) {
                    "Bật"
                } else {
                    "Tắt"
                };
                send_text(combo, CB_ADDSTRING, 0, &format!("{name}  ·  {status}"));
            }
        }
        let index =
            selected.and_then(|name| self.provider_names.iter().position(|item| item == &name));
        send(combo, CB_SETCURSEL, index.unwrap_or(0), 0);
        self.rebuild_native();
        self.update_external_controls();
    }

    fn update_external_controls(&self) {
        let selected = self.selected_provider();
        let enabled = selected.is_some_and(|name| {
            self.pages
                .config()
                .is_ok_and(|config| config.external_mcp.enabled.contains(name))
        });
        let busy = self.external_pending.is_some();
        let label = if enabled { "Tắt" } else { "Bật" };
        send_text(self.controls.external_toggle, WM_SETTEXT, 0, label);
        let status = if busy {
            "Đang dò…".into()
        } else if enabled {
            match selected.and_then(|name| self.external_catalogs.get(name)) {
                Some(catalog) if catalog.error.is_some() => "Lỗi provider".into(),
                Some(catalog) => format!("{} công cụ", catalog.tools.len()),
                None => "Chưa dò".into(),
            }
        } else {
            String::new()
        };
        send_text(self.controls.external_status, WM_SETTEXT, 0, &status);
        unsafe {
            let _ = EnableWindow(self.controls.external_select, selected.is_some());
            let _ = EnableWindow(self.controls.external_toggle, !busy && selected.is_some());
            let _ = EnableWindow(self.controls.external_discover, !busy && enabled);
        }
    }

    fn open_external_catalog(&mut self) {
        self.sync_external_choices();
        self.show_rows();
        if self.external_catalogs.is_empty() {
            self.load_external(None);
        }
    }

    fn toggle_external(&mut self) {
        if self.external_pending.is_some() {
            return;
        }
        let Some(name) = self.selected_provider().map(str::to_owned) else {
            return;
        };
        let Ok(config) = self.pages.config() else {
            return;
        };
        let enable = !config.external_mcp.enabled.contains(&name);
        match self.pages.set_external_provider(&name, enable) {
            Ok(()) => {
                self.notice = if enable {
                    format!("Đã bật {name}.")
                } else {
                    format!("Đã tắt {name}. Mở lại kết nối MCP để nạp thay đổi.")
                };
                self.sync_external_choices();
                self.show_rows();
                if enable {
                    self.load_external(Some(&name));
                }
            }
            Err(error) => {
                self.notice = error.to_string();
                self.repaint();
            }
        }
    }

    fn load_external(&mut self, name: Option<&str>) {
        if self.external_pending.is_some() {
            return;
        }
        let Ok(config) = self.pages.config() else {
            return;
        };
        let mut settings = config.external_mcp.clone();
        if let Some(name) = name {
            settings.enabled.retain(|provider| provider == name);
        }
        if settings.enabled.is_empty() {
            return;
        }
        let workspaces = config.workspaces.clone();
        let (send, receive) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("external-catalog".into())
            .spawn(move || {
                let result = (|| -> ExternalDiscovery {
                    let workspaces = Workspaces::new(workspaces)?;
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    let host = external::Host::new(&settings, workspaces.entries());
                    Ok(runtime.block_on(host.catalogs()))
                })();
                let _ = send.send(result);
            });
        if let Err(error) = worker {
            self.notice = format!("Không khởi động được tác vụ dò provider: {error}");
        } else {
            self.external_pending = Some(receive);
            self.notice.clear();
            let _ = unsafe { SetTimer(Some(self.window), EXTERNAL_TIMER, 100, None) };
        }
        self.update_external_controls();
        self.repaint();
    }

    fn poll_external(&mut self) {
        let Some(pending) = &self.external_pending else {
            return;
        };
        let result = match pending.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow!("Tác vụ dò provider đã dừng.")),
        };
        self.external_pending = None;
        let _ = unsafe { KillTimer(Some(self.window), EXTERNAL_TIMER) };
        match result {
            Ok(catalogs) => {
                self.external_catalogs.extend(
                    catalogs
                        .into_iter()
                        .map(|catalog| (catalog.provider.clone(), catalog)),
                );
                self.rebuild_native();
            }
            Err(error) if self.mode == Source::Native => self.notice = error.to_string(),
            Err(_) => {}
        }
        self.update_external_controls();
        if self.mode == Source::Native {
            self.show_rows();
        }
    }

    fn rebuild_native(&mut self) {
        self.native = Catalog::native();
        if let Ok(config) = self.pages.config() {
            self.native.add_external(
                self.external_catalogs
                    .values()
                    .filter(|catalog| config.external_mcp.enabled.contains(&catalog.provider)),
            );
        }
    }

    fn command(&mut self, id: u16) {
        let endpoint = read(self.controls.endpoint).trim().to_owned();
        if let Some(page) = id
            .checked_sub(gui_pages::NAV)
            .and_then(|index| Page::ALL.get(index as usize).copied())
        {
            ACTIVE_PAGE.set(page);
            self.pages.show(page, &endpoint);
            self.layout();
            if page == Page::Tools && self.mode == Source::Gateway && self.gateway.tools.is_empty()
            {
                self.load_gateway(false);
            }
            if page == Page::Tools && self.mode == Source::Native {
                self.open_external_catalog();
            }
            return;
        }
        if (gui_pages::ACTION..gui_pages::ACTION + gui_pages::ACTION_COUNT).contains(&id) {
            self.pages
                .action((id - gui_pages::ACTION) as usize, &endpoint);
            return;
        }
        if (TOOL_ACTION..TOOL_ACTION + 3).contains(&id) {
            self.stage_assignment(["A", "B", ""][usize::from(id - TOOL_ACTION)]);
            return;
        }
        match id {
            gui_pages::TABLE_SELECT => self.pages.select_row(),
            gui_pages::DEVICE_SELECT if self.pages.page == Page::Overview => {
                self.pages.render_overview()
            }
            REFRESH if self.pages.page == Page::Overview => self.pages.refresh_overview(&endpoint),
            REFRESH => self.load_gateway(false),
            CAPTURE_MODE => {
                let index = send(self.controls.capture, CB_GETCURSEL, 0, 0) as usize;
                self.notice = match crate::desktop::feedback::save_mode(index) {
                    Ok(()) => {
                        "Đã lưu chế độ chụp cho các phiên được cấp quyền trên máy này.".into()
                    }
                    Err(_) => {
                        send(
                            self.controls.capture,
                            CB_SETCURSEL,
                            crate::desktop::feedback::selected() as usize,
                            0,
                        );
                        "Không lưu được chế độ chụp.".into()
                    }
                };
                unsafe {
                    let _ = InvalidateRect(Some(self.window), None, false);
                }
            }
            MODE => {
                self.mode = if send(self.controls.mode, CB_GETCURSEL, 0, 0) == 1 {
                    Source::Native
                } else {
                    Source::Gateway
                };
                send(self.controls.filter, CB_SETCURSEL, 0, 0);
                self.notice.clear();
                self.layout();
                if self.mode == Source::Native {
                    self.open_external_catalog();
                } else {
                    self.show_rows();
                    if self.gateway.tools.is_empty() {
                        self.load_gateway(false);
                    }
                }
            }
            SEARCH | FILTER => self.show_rows(),
            EXTERNAL_SELECT => {
                self.notice.clear();
                self.update_external_controls();
                self.repaint();
            }
            EXTERNAL_TOGGLE => self.toggle_external(),
            EXTERNAL_DISCOVER => {
                if let Some(name) = self.selected_provider().map(str::to_owned) {
                    self.load_external(Some(&name));
                }
            }
            EXPAND_GROUPS | COLLAPSE_GROUPS => self
                .tool_list
                .set_groups_open(self.controls.table, id == EXPAND_GROUPS),
            COPY => self.copy_config(),
            HIDE => visible(self.window, false),
            SETUP => {
                if let Err(error) = crate::setup::launch() {
                    self.notice = error.to_string();
                    self.repaint();
                }
            }
            id if id == TOOL_ACTION + 3 => self.load_gateway(true),
            _ => {}
        }
    }

    fn stage_assignment(&mut self, shard: &str) {
        let Some(previous) = &self.gateway.assignments else {
            return;
        };
        let mut changes = self.draft.take().unwrap_or_else(|| previous.clone());
        let mut index = usize::MAX;
        let mut updated = 0;
        while let Ok(next) = usize::try_from(send(
            self.controls.table,
            LVM_GETNEXTITEM,
            index,
            LVNI_SELECTED as isize,
        )) {
            index = next;
            if let Some(tool) = self.tool_list.items.get(next).filter(|tool| {
                !tool.name.starts_with("android_")
                    && (self.tool_list.groups.is_empty()
                        || group_is_open(self.controls.table, tool.group))
            }) {
                if shard.is_empty() {
                    changes.remove(&tool.name);
                } else {
                    changes.insert(tool.name.clone(), shard.into());
                }
                updated += 1;
            }
        }
        self.draft = (changes != *previous).then_some(changes);
        self.notice = if updated == 0 {
            "Chọn một hay nhiều công cụ desktop trong bảng.".into()
        } else if self.draft.is_some() {
            "Có thay đổi chưa lưu. Chọn Áp dụng để lưu vào Gateway.".into()
        } else {
            "Cấu hình đã khớp Gateway.".into()
        };
        self.show_rows();
    }

    fn load_gateway(&mut self, apply: bool) {
        if self.pending.is_some() || self.mode != Source::Gateway {
            return;
        }
        let url = read(self.controls.endpoint).trim().to_owned();
        if url.is_empty() {
            self.notice = "Nhập địa chỉ Gateway để làm mới.".into();
            self.repaint();
            return;
        }
        let changes = if apply {
            if url != self.catalog_url {
                return;
            }
            self.gateway.assignments.clone().zip(self.draft.clone())
        } else {
            None
        };
        if apply && changes.is_none() {
            return;
        }
        let limit = self.gateway.limit;
        let (send, receive) = mpsc::channel();
        let worker_url = url.clone();
        let token = if url == self.startup_gateway {
            std::env::var(crate::compat::TOKEN_ENV).ok()
        } else {
            None
        };
        let worker = std::thread::Builder::new()
            .name("gateway-catalog".into())
            .spawn(move || {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(anyhow::Error::from)
                    .and_then(|runtime| {
                        runtime.block_on(async {
                            if let Some((before, changes)) = changes {
                                backend::save_assignments(&worker_url, &before, &changes, limit)
                                    .await?;
                            }
                            gui_data::gateway(&worker_url, token).await
                        })
                    });
                let _ = send.send(result);
            });
        if worker.is_err() {
            self.notice = "Không khởi động được tác vụ đọc Gateway.".into();
        } else {
            if url != self.catalog_url {
                self.draft = None;
            }
            self.catalog_url = url;
            self.applying = apply;
            self.pending = Some(receive);
            self.notice = if apply {
                "Đang lưu phân bổ công cụ…"
            } else {
                "Đang đọc catalog Gateway…"
            }
            .into();
            unsafe {
                let _ = SetTimer(Some(self.window), LOADING_TIMER, 100, None);
            }
        }
        self.layout();
    }

    fn poll_gateway(&mut self) {
        let Some(pending) = &self.pending else { return };
        let result = match pending.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow!("Tác vụ đọc Gateway đã dừng.")),
        };
        self.pending = None;
        let _ = unsafe { KillTimer(Some(self.window), LOADING_TIMER) };
        let notice = match result {
            Ok(catalog) => {
                let changed = self.gateway.assignments != catalog.assignments;
                self.gateway = catalog;
                if self.gateway.shared && self.mode == Source::Gateway {
                    send(self.controls.filter, CB_SETCURSEL, 0, 0);
                }
                if self.applying {
                    self.draft = None;
                    "Đã áp dụng phân bổ công cụ vào Gateway.".into()
                } else if changed && self.draft.is_some() {
                    self.draft = None;
                    "Gateway có cấu hình mới. Đã tải lại các phân bổ trên máy.".into()
                } else if self.draft.is_some() {
                    "Có thay đổi chưa lưu. Chọn Áp dụng để lưu vào Gateway.".into()
                } else {
                    String::new()
                }
            }
            Err(error) => {
                if !self.applying {
                    self.gateway = Catalog {
                        status: format!("Gateway chưa kết nối · {error}"),
                        ..Default::default()
                    };
                    self.draft = None;
                    String::new()
                } else {
                    format!("Chưa áp dụng được · {error}")
                }
            }
        };
        self.applying = false;
        self.layout();
        if self.mode == Source::Gateway {
            self.notice = notice;
            self.show_rows();
        }
    }

    fn show_rows(&mut self) {
        let search = read(self.controls.search).trim().to_lowercase();
        let filter = if self.current().shared {
            0
        } else {
            send(self.controls.filter, CB_GETCURSEL, 0, 0)
        };
        let table = self.controls.table;
        self.tool_list.remember_groups(table);
        let mut grouped_rows: BTreeMap<&ToolGroup, Vec<(&Row, &str, &str)>> = BTreeMap::new();
        for row in &self.current().tools {
            let (shard, enabled, state) = if self.mode == Source::Gateway && row.shard != "Android"
            {
                self.draft
                    .as_ref()
                    .map_or((row.shard.as_str(), row.enabled, row.state), |draft| {
                        let shard = draft.get(&row.name).map_or("—", String::as_str);
                        (
                            shard,
                            shard != "—",
                            if shard == "—" {
                                "Đang tắt"
                            } else {
                                "Đang bật"
                            },
                        )
                    })
            } else {
                (row.shard.as_str(), row.enabled, row.state)
            };
            let visible = match filter {
                1 => enabled,
                2 => shard == "A",
                3 => shard == "B",
                4 => shard == "Android",
                5 => !enabled,
                _ => true,
            };
            if visible && row.matches_search(&search) {
                grouped_rows
                    .entry(&row.group)
                    .or_default()
                    .push((row, shard, state));
            }
        }
        send(table, WM_SETREDRAW, 0, 0);
        send(table, LVM_ENABLEGROUPVIEW, 0, 0);
        send(table, LVM_DELETEALLITEMS, 0, 0);
        send(table, LVM_REMOVEALLGROUPS, 0, 0);
        let mut items = Vec::new();
        let mut groups = Vec::new();
        let mut counts = Vec::new();
        for (group, rows) in grouped_rows {
            let first = items.len();
            for (row, shard, state) in rows {
                if insert_tool_row(table, items.len(), row, shard, state) {
                    items.push(RenderedTool {
                        name: row.name.clone(),
                        group: groups.len(),
                    });
                }
            }
            if items.len() > first {
                groups.push(group.clone());
                counts.push(items.len() - first);
            }
        }

        // Common Controls needs rows before it will accept group headers.
        let headers_added = groups
            .iter()
            .zip(counts)
            .enumerate()
            .all(|(id, (group, count))| {
                let title = format!("{}  ·  {count}", group.title());
                insert_tool_group(table, id, &title)
            });
        let rows_grouped = headers_added
            && items.iter().enumerate().all(|(index, tool)| {
                let item = LVITEMW {
                    mask: LVIF_GROUPID,
                    iItem: index as i32,
                    iGroupId: tool.group as i32,
                    ..Default::default()
                };
                send(table, LVM_SETITEMW, 0, ptr(&item)) != 0
            });
        if !groups.is_empty() && rows_grouped && send(table, LVM_ENABLEGROUPVIEW, 1, 0) >= 0 {
            for (id, group) in groups.iter().enumerate() {
                let open = !search.is_empty()
                    || self
                        .tool_list
                        .expanded
                        .contains(&(self.mode, group.clone()));
                set_group_open(table, id, open);
            }
        } else {
            send(table, LVM_ENABLEGROUPVIEW, 0, 0);
            send(table, LVM_REMOVEALLGROUPS, 0, 0);
            groups.clear();
        }

        self.tool_list.items = items;
        self.tool_list.groups = groups;
        self.tool_list.mode = self.mode;
        self.tool_list.searching = !search.is_empty();
        self.tool_buttons();
        send(table, WM_SETREDRAW, 1, 0);
        let _ = unsafe { InvalidateRect(Some(table), None, true) };
        self.repaint();
    }

    fn copy_config(&mut self) {
        if self.mode == Source::Gateway && self.gateway.shared {
            let result = (|| -> Result<()> {
                let endpoint = read(self.controls.endpoint);
                anyhow::ensure!(
                    endpoint.trim() == self.catalog_url,
                    "Chọn Làm mới sau khi đổi địa chỉ Gateway."
                );
                let url = crate::compat::validate_url(endpoint.trim())?.join("mcp")?;
                arboard::Clipboard::new()
                    .and_then(|mut clipboard| clipboard.set_text(url.as_str()))
                    .context("Không sao chép được URL MCP")?;
                Ok(())
            })();
            self.notice = result.map_or_else(
                |error| error.to_string(),
                |_| "Đã sao chép URL MCP của Gateway Shared.".into(),
            );
            self.repaint();
            return;
        }
        let result = (|| -> Result<()> {
            let exe = std::env::current_exe()?;
            let endpoint = read(self.controls.endpoint);
            let (mode, endpoint, desktop) = if self.mode == Source::Gateway {
                (crate::McpMode::Compat, Some(endpoint.trim()), None)
            } else {
                let enabled = send(self.controls.desktop, BM_GETCHECK, 0, 0) == 1;
                (crate::McpMode::Stdio, None, Some(enabled))
            };
            self.pages.save_mcp_profile(mode, endpoint, desktop)?;

            let path = self.pages.config_path();
            let mut args = vec!["mcp".to_owned()];
            if path != backend::default_config_path() {
                args.extend(["--config".into(), path.to_string_lossy().into_owned()]);
            }
            let entry = json!({"mcpServers":{"agentbridge-rust":{"command":exe,"args":args}}});
            let copy = serde_json::to_string_pretty(&entry)
                .context("Đã lưu hồ sơ. Không tạo được cấu hình MCP")?;
            arboard::Clipboard::new()
                .and_then(|mut clipboard| clipboard.set_text(copy))
                .context("Đã lưu hồ sơ. Không sao chép được vào clipboard")?;
            Ok(())
        })();
        self.notice = match result {
            Ok(()) => "Đã lưu hồ sơ và sao chép cấu hình MCP một lần vào clipboard.".into(),
            Err(error) => error.to_string(),
        };
        self.repaint();
    }

    fn repaint(&self) {
        let _ = unsafe { InvalidateRect(Some(self.window), None, false) };
    }

    fn paint(&self, surface: HDC) {
        let (width, height) = self.dimensions();
        let content = width - CONTENT_LEFT - CONTENT_PADDING;
        let draw = Draw {
            hdc: surface,
            dpi: self.dpi,
        };
        draw.fill((0, 0, width, height), BACKGROUND);
        draw.fill((0, 0, SIDEBAR_WIDTH, height), SIDEBAR);
        draw.fill((SIDEBAR_WIDTH - 1, 0, 1, height), DIVIDER);
        let logo = draw.area((14, 24, 34, 34));
        let _ = unsafe {
            DrawIconEx(
                surface,
                logo.left,
                logo.top,
                self.icon,
                logo.right - logo.left,
                logo.bottom - logo.top,
                0,
                None,
                DI_NORMAL,
            )
        };
        draw.text(
            &self.fonts.label,
            (58, 23, 125, 21),
            "AgentBridge Rust",
            INK,
        );
        draw.text(
            &self.fonts.normal,
            (58, 43, 125, 17),
            "Control center",
            SUBTLE,
        );

        let page = self.pages.page;
        draw.text(
            &self.fonts.title,
            (
                CONTENT_LEFT,
                22,
                content - if page == Page::Tools { 420 } else { 165 },
                38,
            ),
            page.name(),
            INK,
        );
        match page {
            Page::Overview => self.paint_overview(&draw, content, height),
            Page::Tools => self.paint_tools(&draw, content, height),
            _ => {}
        }
    }

    fn paint_overview(&self, draw: &Draw, width: i32, height: i32) {
        let overview = self.pages.overview();
        let connected = overview.online_devices > 0;
        let agent_status = if connected {
            format!("{} đang kết nối", overview.online_devices)
        } else {
            "Chưa kết nối".into()
        };
        draw.text(
            &self.fonts.normal,
            (CONTENT_LEFT, 62, width, 22),
            "Trạng thái kết nối, thiết bị mặc định và địa chỉ MCP",
            SUBTLE,
        );
        let cards = [
            (
                "Gateway",
                "\u{e950}",
                if overview.online {
                    "Đang chạy"
                } else {
                    "Chưa kết nối"
                },
                overview.online,
            ),
            (
                "Windows Agent",
                "\u{e7f4}",
                agent_status.as_str(),
                connected,
            ),
            (
                "Tunnel",
                "\u{e753}",
                if overview.tunnel.is_some() {
                    "Có endpoint"
                } else {
                    "Chưa có endpoint"
                },
                overview.tunnel.is_some(),
            ),
        ];
        let card_width = (width - 24) / 3;
        for (index, (label, icon, status, ready)) in cards.into_iter().enumerate() {
            let left = CONTENT_LEFT + index as i32 * (card_width + 12);
            let card_width = if index == 2 {
                CONTENT_LEFT + width - left
            } else {
                card_width
            };
            draw.panel((left, 104, card_width, 70), BACKGROUND, DIVIDER);
            draw.panel((left + 14, 121, 35, 35), SIDEBAR, SIDEBAR);
            draw.text(&self.fonts.icon, (left + 24, 121, 25, 35), icon, ACCENT);
            draw.text(
                &self.fonts.label,
                (left + 62, 115, card_width - 72, 22),
                label,
                INK,
            );
            let badge_width = 119.min(card_width - 76);
            let (badge_bg, badge_text) = if ready {
                (POSITIVE_BG, POSITIVE)
            } else {
                (SIDEBAR, SUBTLE)
            };
            draw.panel((left + 62, 141, badge_width, 20), badge_bg, badge_bg);
            draw.text(
                &self.fonts.normal,
                (left + 68, 141, badge_width - 11, 20),
                status,
                badge_text,
            );
        }
        draw.panel(
            (CONTENT_LEFT, 188, width, height - 286),
            BACKGROUND,
            DIVIDER,
        );
        for (label, y) in [("MCP qua tunnel", OVERVIEW_TUNNEL_Y), ("Thư mục log", 391)] {
            draw.text(
                &self.fonts.label,
                (CONTENT_LEFT + 17, y, 125, 28),
                label,
                SUBTLE,
            );
        }
        let value_left = CONTENT_LEFT + OVERVIEW_VALUE_OFFSET;
        let value_width = width - OVERVIEW_VALUE_OFFSET - 18;
        draw.text(
            &self.fonts.normal,
            (value_left, OVERVIEW_TUNNEL_Y, value_width - 142, 28),
            overview.tunnel.as_deref().unwrap_or("Chưa có địa chỉ"),
            INK,
        );
        draw.text(
            &self.fonts.normal,
            (value_left, 391, value_width, 28),
            &overview.log_dir().to_string_lossy(),
            INK,
        );
    }

    fn paint_tools(&self, draw: &Draw, width: i32, height: i32) {
        let gateway = self.mode == Source::Gateway;
        let catalog = self.current();
        let cards: Vec<_> = if catalog.shared {
            let external = catalog
                .tools
                .iter()
                .filter(|row| matches!(row.group, ToolGroup::External(_)))
                .count();
            vec![
                ("Tổng công cụ", catalog.tools.len()),
                ("Công cụ tích hợp", catalog.tools.len() - external),
                ("External MCP", external),
            ]
        } else if gateway {
            let active = catalog.tools.iter().filter(|row| row.enabled).count();
            let count = |shard| {
                catalog
                    .tools
                    .iter()
                    .filter(|row| row.enabled && row.shard == shard)
                    .count()
            };
            vec![
                ("Đang bật", active),
                ("Tổng công cụ", catalog.tools.len()),
                ("Kết nối A", count("A")),
                ("Kết nối B", count("B")),
            ]
        } else {
            let desktop = catalog
                .tools
                .iter()
                .filter(|row| row.source == "Desktop")
                .count();
            let external = catalog
                .tools
                .iter()
                .filter(|row| matches!(row.group, ToolGroup::External(_)))
                .count();
            let native = catalog.tools.len() - external;
            vec![
                ("Công cụ Rust", native),
                ("Tệp & workspace", native - desktop),
                ("Windows Desktop", desktop),
                ("External MCP", external),
            ]
        };
        let top = 121;
        let card_width = (width - (cards.len() as i32 - 1) * 12) / cards.len() as i32;
        for (index, (label, number)) in cards.into_iter().enumerate() {
            let left = CONTENT_LEFT + index as i32 * (card_width + 12);
            draw.panel((left, top, card_width, 66), BACKGROUND, DIVIDER);
            let text = if catalog.ready {
                number.to_string()
            } else {
                "—".into()
            };
            draw.text(
                &self.fonts.number,
                (left + 14, top + 5, card_width - 24, 33),
                &text,
                INK,
            );
            draw.text(
                &self.fonts.normal,
                (left + 14, top + 38, card_width - 24, 21),
                label,
                SUBTLE,
            );
        }
        draw.text(
            &self.fonts.normal,
            (CONTENT_LEFT, height - 57, width - 196, 21),
            &format!(
                "{} / {} công cụ · {} nhóm",
                self.tool_list.items.len(),
                catalog.tools.len(),
                self.tool_list.groups.len()
            ),
            INK,
        );
        let external_error = (self.mode == Source::Native)
            .then(|| self.selected_provider())
            .flatten()
            .and_then(|name| self.external_catalogs.get(name))
            .and_then(|catalog| {
                catalog
                    .error
                    .as_ref()
                    .map(|error| format!("{} · {error}", catalog.provider))
            });
        let detail = if !self.notice.is_empty() {
            &self.notice
        } else if let Some(error) = &external_error {
            error
        } else if catalog.ready && self.tool_list.items.is_empty() {
            "Không có công cụ khớp với tìm kiếm hoặc bộ lọc."
        } else {
            &catalog.status
        };
        draw.text(
            &self.fonts.normal,
            (CONTENT_LEFT, height - 35, width - 196, 21),
            detail,
            SUBTLE,
        );
    }
}

fn insert_tool_row(table: HWND, index: usize, row: &Row, shard: &str, state: &str) -> bool {
    let mut name = utf16(&row.name);
    let item = LVITEMW {
        mask: LVIF_TEXT,
        iItem: index as i32,
        pszText: PWSTR(name.as_mut_ptr()),
        ..Default::default()
    };
    let index = send(table, LVM_INSERTITEMW, 0, ptr(&item));
    if index < 0 {
        return false;
    }
    for (offset, field) in [row.source.as_str(), shard, state].into_iter().enumerate() {
        let mut text = utf16(field);
        let item = LVITEMW {
            iSubItem: (offset + 1) as i32,
            pszText: PWSTR(text.as_mut_ptr()),
            ..Default::default()
        };
        send(table, LVM_SETITEMTEXTW, index as usize, ptr(&item));
    }
    true
}

fn insert_tool_group(table: HWND, id: usize, title: &str) -> bool {
    let mut title = utf16(title);
    let group = LVGROUP {
        cbSize: size_of::<LVGROUP>() as u32,
        mask: LVGF_GROUPID | LVGF_HEADER | LVGF_STATE,
        pszHeader: PWSTR(title.as_mut_ptr()),
        iGroupId: id as i32,
        stateMask: LVGS_COLLAPSIBLE,
        state: LVGS_COLLAPSIBLE,
        ..Default::default()
    };
    send(table, LVM_INSERTGROUP, usize::MAX, ptr(&group)) >= 0
}

fn group_is_open(table: HWND, id: usize) -> bool {
    send(table, LVM_GETGROUPSTATE, id, LVGS_COLLAPSED.0 as isize) == 0
}

fn set_group_open(table: HWND, id: usize, open: bool) {
    let group = LVGROUP {
        cbSize: size_of::<LVGROUP>() as u32,
        mask: LVGF_STATE,
        stateMask: LVGS_COLLAPSED,
        state: if open { LVGS_NORMAL } else { LVGS_COLLAPSED },
        ..Default::default()
    };
    send(table, LVM_SETGROUPINFO, id, ptr(&group));
}

fn group_header_rect(table: HWND, id: usize) -> Option<RECT> {
    let mut rect = RECT {
        top: LVGGR_HEADER as i32,
        ..Default::default()
    };
    (send(table, LVM_GETGROUPRECT, id, (&raw mut rect) as isize) != 0).then_some(rect)
}

fn draw_group_headers(table: HWND, hdc: HDC) {
    let count = send(table, LVM_GETGROUPCOUNT, 0, 0).max(0) as usize;
    if count == 0 {
        return;
    }
    let header = HWND(send(table, LVM_GETHEADER, 0, 0) as *mut _);
    let mut columns = RECT::default();
    let mut client = RECT::default();
    let saved = unsafe {
        let _ = GetClientRect(header, &mut columns);
        let _ = GetClientRect(table, &mut client);
        let saved = SaveDC(hdc);
        IntersectClipRect(
            hdc,
            client.left,
            columns.bottom,
            client.right,
            client.bottom,
        );
        saved
    };
    for id in 0..count {
        if let Some(rect) = group_header_rect(table, id)
            && rect.bottom > columns.bottom
            && rect.top < client.bottom
        {
            draw_group_header(table, hdc, id, rect);
        }
    }
    let _ = unsafe { RestoreDC(hdc, saved) };
}

fn draw_group_header(table: HWND, hdc: HDC, id: usize, rect: RECT) {
    let mut title = [0u16; 256];
    let mut group = LVGROUP {
        cbSize: size_of::<LVGROUP>() as u32,
        mask: LVGF_HEADER,
        pszHeader: PWSTR(title.as_mut_ptr()),
        cchHeader: title.len() as i32,
        ..Default::default()
    };
    if send(table, LVM_GETGROUPINFO, id, (&raw mut group) as isize) < 0 {
        return;
    }
    let len = title
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(title.len());
    let title = String::from_utf16_lossy(&title[..len]);
    let font = HFONT(send(table, WM_GETFONT, 0, 0) as *mut _);
    let dpi = unsafe { GetDpiForWindow(table) }.max(96) as i32;
    let dp = |value| scale(value, dpi);
    let open = group_is_open(table, id);
    fill_rect(hdc, &rect, if open { FIELD_BACKGROUND } else { SIDEBAR });
    fill_rect(
        hdc,
        &RECT {
            top: rect.bottom - 1,
            ..rect
        },
        DIVIDER,
    );
    let arrow = RECT {
        left: rect.left + dp(7),
        right: rect.left + dp(23),
        ..rect
    };
    text_rect(
        hdc,
        font,
        arrow,
        if open { "▾" } else { "▸" },
        ACCENT,
        DT_CENTER,
    );
    let label = RECT {
        left: rect.left + dp(28),
        right: rect.right - dp(9),
        ..rect
    };
    text_rect(hdc, font, label, &title, INK, DT_LEFT);
    if send(table, LVM_GETGROUPSTATE, id, LVGS_FOCUSED.0 as isize) != 0 {
        let _ = unsafe { DrawFocusRect(hdc, &rect) };
    }
}

struct Fonts {
    normal: Font,
    label: Font,
    title: Font,
    number: Font,
    icon: Font,
}

impl Fonts {
    fn new(dpi: i32) -> Self {
        Self {
            normal: Font::new(14, 400, dpi),
            label: Font::new(14, 600, dpi),
            title: Font::new(30, 650, dpi),
            number: Font::new(27, 650, dpi),
            icon: Font::named(16, 400, dpi, w!("Segoe MDL2 Assets")),
        }
    }
}

struct Font(HFONT);

impl Font {
    fn new(height: i32, weight: i32, dpi: i32) -> Self {
        Self::named(height, weight, dpi, w!("Segoe UI"))
    }

    fn named(height: i32, weight: i32, dpi: i32, face: PCWSTR) -> Self {
        Self(unsafe {
            CreateFontW(
                -scale(height, dpi),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                face,
            )
        })
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        let _ = unsafe { DeleteObject(self.0.into()) };
    }
}

struct Draw {
    hdc: HDC,
    dpi: i32,
}

impl Draw {
    fn area(&self, (x, y, w, h): (i32, i32, i32, i32)) -> RECT {
        RECT {
            left: scale(x, self.dpi),
            top: scale(y, self.dpi),
            right: scale(x + w, self.dpi),
            bottom: scale(y + h, self.dpi),
        }
    }

    fn fill(&self, bounds: (i32, i32, i32, i32), color: COLORREF) {
        fill_rect(self.hdc, &self.area(bounds), color);
    }

    fn panel(&self, bounds: (i32, i32, i32, i32), color: COLORREF, border: COLORREF) {
        panel_rect(
            self.hdc,
            &self.area(bounds),
            color,
            border,
            scale(7, self.dpi),
        );
    }

    fn text(&self, font: &Font, bounds: (i32, i32, i32, i32), text: &str, color: COLORREF) {
        text_rect(self.hdc, font.0, self.area(bounds), text, color, DT_LEFT);
    }
}

fn fill_rect(hdc: HDC, rect: &RECT, color: COLORREF) {
    unsafe {
        SetDCBrushColor(hdc, color);
        FillRect(hdc, rect, HBRUSH(GetStockObject(DC_BRUSH).0));
    }
}

fn panel_rect(hdc: HDC, rect: &RECT, color: COLORREF, border: COLORREF, radius: i32) {
    unsafe {
        let old_brush = SelectObject(hdc, GetStockObject(DC_BRUSH));
        let old_pen = SelectObject(hdc, GetStockObject(DC_PEN));
        SetDCBrushColor(hdc, color);
        SetDCPenColor(hdc, border);
        let _ = RoundRect(
            hdc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius,
            radius,
        );
        let _ = SelectObject(hdc, old_pen);
        let _ = SelectObject(hdc, old_brush);
    }
}

fn text_rect(
    hdc: HDC,
    font: HFONT,
    mut rect: RECT,
    text: &str,
    color: COLORREF,
    alignment: DRAW_TEXT_FORMAT,
) {
    let mut text: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let previous = SelectObject(hdc, font.into());
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, color);
        DrawTextW(
            hdc,
            &mut text,
            &mut rect,
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX | alignment,
        );
        let _ = SelectObject(hdc, previous);
    }
}

fn draw_item(window: HWND, item: &DRAWITEMSTRUCT) {
    let font = HFONT(send(item.hwndItem, WM_GETFONT, 0, 0) as *mut _);
    let dp = |value| scale(value, unsafe { GetDpiForWindow(window) }.max(96) as i32);
    let mut rect = item.rcItem;
    let has_state = |state: ODS_FLAGS| item.itemState.0 & state.0 != 0;
    let disabled = has_state(ODS_DISABLED);
    let selected = has_state(ODS_SELECTED);
    if item.CtlType == ODT_COMBOBOX {
        let text = if item.itemID == u32::MAX {
            "Chọn thiết bị".to_owned()
        } else {
            let index = item.itemID as usize;
            let len = send(item.hwndItem, CB_GETLBTEXTLEN, index, 0).max(0) as usize;
            let mut label = vec![0u16; len + 1];
            send(
                item.hwndItem,
                CB_GETLBTEXT,
                index,
                label.as_mut_ptr() as isize,
            );
            String::from_utf16_lossy(&label[..len])
        };
        fill_rect(
            item.hDC,
            &rect,
            if selected { DIVIDER } else { FIELD_BACKGROUND },
        );
        rect.left += dp(8);
        rect.right -= dp(4);
        text_rect(
            item.hDC,
            font,
            rect,
            &text,
            if disabled { SUBTLE } else { INK },
            DT_LEFT,
        );
        return;
    }

    let navigation = item
        .CtlID
        .checked_sub(u32::from(gui_pages::NAV))
        .and_then(|index| Page::ALL.get(index as usize));
    let active = navigation.is_some_and(|page| *page == ACTIVE_PAGE.get());
    let primary = !disabled && (active || item.CtlID == u32::from(COPY));
    let canvas = if navigation.is_some() || item.CtlID == u32::from(HIDE) {
        SIDEBAR
    } else {
        BACKGROUND
    };
    let fill = if selected {
        DIVIDER
    } else if primary {
        ACCENT
    } else {
        canvas
    };
    let border = if navigation.is_some() || primary {
        fill
    } else {
        DIVIDER
    };
    fill_rect(item.hDC, &rect, canvas);
    panel_rect(item.hDC, &rect, fill, border, dp(7));
    let text_color = if primary && !selected {
        BACKGROUND
    } else if disabled {
        COLORREF(0x8a8a8a)
    } else {
        INK
    };
    let alignment = if let Some(page) = navigation {
        let icon = match page {
            Page::Overview => "\u{e80f}",
            Page::Workspaces => "\u{e8b7}",
            Page::Tools => "\u{e90f}",
            Page::Runtime => "\u{e950}",
            Page::Android => "\u{e8ea}",
            Page::Settings => "\u{e713}",
        };
        let icon_font = Font::named(
            15,
            400,
            unsafe { GetDpiForWindow(window) }.max(96) as i32,
            w!("Segoe MDL2 Assets"),
        );
        let icon_rect = RECT {
            left: rect.left + dp(12),
            right: rect.left + dp(33),
            ..rect
        };
        text_rect(item.hDC, icon_font.0, icon_rect, icon, text_color, DT_LEFT);
        rect.left += dp(36);
        DT_LEFT
    } else {
        rect.left += dp(3);
        DT_CENTER
    };
    rect.right -= dp(3);
    text_rect(
        item.hDC,
        font,
        rect,
        &read(item.hwndItem),
        text_color,
        alignment,
    );
    if has_state(ODS_FOCUS) && !has_state(ODS_NOFOCUSRECT) {
        let focus = RECT {
            left: item.rcItem.left + dp(3),
            top: item.rcItem.top + dp(3),
            right: item.rcItem.right - dp(3),
            bottom: item.rcItem.bottom - dp(3),
        };
        let _ = unsafe { DrawFocusRect(item.hDC, &focus) };
    }
}

pub fn combo_height(control: HWND, dpi: i32) {
    send(
        control,
        CB_SETITEMHEIGHT,
        usize::MAX,
        scale(22, dpi) as isize,
    );
    send(control, CB_SETITEMHEIGHT, 0, scale(24, dpi) as isize);
}

fn draw_checkbox(item: &NMCUSTOMDRAW) {
    let control = item.hdr.hwndFrom;
    let font = HFONT(send(control, WM_GETFONT, 0, 0) as *mut _);
    let dpi = unsafe { GetDpiForWindow(control) }.max(96) as i32;
    let dp = |value| scale(value, dpi);
    let checked = send(control, BM_GETCHECK, 0, 0) == BST_CHECKED.0 as isize;
    let rect = item.rc;
    let center = (rect.top + rect.bottom) / 2;
    let mark = RECT {
        left: rect.left + dp(1),
        top: center - dp(7),
        right: rect.left + dp(15),
        bottom: center + dp(7),
    };
    fill_rect(item.hdc, &rect, BACKGROUND);
    panel_rect(
        item.hdc,
        &mark,
        if checked { ACCENT } else { FIELD_BACKGROUND },
        if checked { ACCENT } else { SUBTLE },
        dp(4),
    );
    if checked {
        text_rect(item.hdc, font, mark, "✓", BACKGROUND, DT_CENTER);
    }
    let label = RECT {
        left: rect.left + dp(23),
        ..rect
    };
    text_rect(item.hdc, font, label, &read(control), INK, DT_LEFT);
    if item.uItemState.0 & CDIS_FOCUS.0 != 0 {
        let _ = unsafe { DrawFocusRect(item.hdc, &rect) };
    }
}

pub fn theme_list(list: HWND) {
    send(list, LVM_SETBKCOLOR, 0, BACKGROUND.0 as isize);
    send(list, LVM_SETTEXTBKCOLOR, 0, BACKGROUND.0 as isize);
    send(list, LVM_SETTEXTCOLOR, 0, INK.0 as isize);
    let header = HWND(send(list, LVM_GETHEADER, 0, 0) as *mut _);
    unsafe {
        let _ = SetWindowTheme(list, w!("DarkMode_Explorer"), PCWSTR::null());
        let _ = SetWindowTheme(header, w!("DarkMode_ItemsView"), PCWSTR::null());
        let _ = SetWindowSubclass(list, Some(list_subclass), 1, header.0 as usize);
    }
}

unsafe extern "system" fn list_subclass(
    list: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    subclass_id: usize,
    header: usize,
) -> LRESULT {
    if message == WM_NCDESTROY {
        let _ = unsafe { RemoveWindowSubclass(list, Some(list_subclass), subclass_id) };
    }
    if matches!(message, WM_LBUTTONDOWN | WM_LBUTTONUP | WM_LBUTTONDBLCLK)
        && unsafe { GetDlgCtrlID(list) } == i32::from(CATALOG_LIST)
    {
        let x = lparam.0 as i16 as i32;
        let y = (lparam.0 >> 16) as i16 as i32;
        let group_count = send(list, LVM_GETGROUPCOUNT, 0, 0).max(0) as usize;
        if let Some(id) = (0..group_count).find(|id| {
            group_header_rect(list, *id).is_some_and(|rect| {
                (rect.left..rect.right).contains(&x) && (rect.top..rect.bottom).contains(&y)
            })
        }) {
            // Keep clicks on group headers separate from item selection.
            if message == WM_LBUTTONDOWN {
                set_group_open(list, id, !group_is_open(list, id));
            }
            return LRESULT(0);
        }
    }
    if message == WM_NOTIFY && lparam.0 != 0 {
        let notification = unsafe { &*(lparam.0 as *const NMHDR) };
        if notification.hwndFrom.0 as usize == header && notification.code == NM_CUSTOMDRAW {
            let item = unsafe { &*(lparam.0 as *const NMCUSTOMDRAW) };
            match item.dwDrawStage {
                CDDS_PREPAINT => return LRESULT(CDRF_NOTIFYITEMDRAW as isize),
                CDDS_ITEMPREPAINT => {
                    draw_column(item);
                    return LRESULT(CDRF_SKIPDEFAULT as isize);
                }
                _ => {}
            }
        }
    }
    unsafe { DefSubclassProc(list, message, wparam, lparam) }
}

fn draw_column(item: &NMCUSTOMDRAW) {
    let header = item.hdr.hwndFrom;
    let mut label = [0u16; 64];
    let mut column = HDITEMW {
        mask: HDI_TEXT,
        pszText: PWSTR(label.as_mut_ptr()),
        cchTextMax: label.len() as i32,
        ..Default::default()
    };
    send(
        header,
        HDM_GETITEMW,
        item.dwItemSpec,
        (&raw mut column) as isize,
    );
    let length = label.iter().position(|c| *c == 0).unwrap_or(label.len());
    let font = HFONT(send(header, WM_GETFONT, 0, 0) as *mut _);
    let dpi = unsafe { GetDpiForWindow(header) }.max(96) as i32;
    fill_rect(item.hdc, &item.rc, SIDEBAR);
    fill_rect(
        item.hdc,
        &RECT {
            left: item.rc.right - 1,
            ..item.rc
        },
        DIVIDER,
    );
    let text = RECT {
        left: item.rc.left + scale(7, dpi),
        right: item.rc.right - scale(5, dpi),
        ..item.rc
    };
    text_rect(
        item.hdc,
        font,
        text,
        &String::from_utf16_lossy(&label[..length]),
        SUBTLE,
        DT_LEFT,
    );
}

struct Tray(NOTIFYICONDATAW);

impl Tray {
    fn new(window: HWND, icon: HICON) -> Option<Self> {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: window,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: TRAY,
            hIcon: icon,
            ..Default::default()
        };
        for (target, value) in data.szTip.iter_mut().zip("AgentBridge Rust".encode_utf16()) {
            *target = value;
        }
        unsafe { Shell_NotifyIconW(NIM_ADD, &data) }
            .as_bool()
            .then_some(Self(data))
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &self.0) };
    }
}

fn restore(window: HWND) {
    unsafe {
        let _ = ShowWindow(window, SW_RESTORE);
        let _ = SetForegroundWindow(window);
    }
}

fn tray_menu(window: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, TRAY_OPEN, w!("Mở AgentBridge Rust"));
        let _ = AppendMenuW(menu, MF_STRING, TRAY_EXIT, w!("Thoát"));
        let mut point = POINT::default();
        let _ = SetForegroundWindow(window);
        let action = if GetCursorPos(&mut point).is_ok() {
            TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                Some(0),
                window,
                None,
            )
            .0 as usize
        } else {
            0
        };
        let _ = DestroyMenu(menu);
        match action {
            TRAY_OPEN => restore(window),
            TRAY_EXIT => {
                let _ = DestroyWindow(window);
            }
            _ => {
                let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn init_capture_choice(combo: HWND) {
    for label in crate::desktop::feedback::MODES {
        send_text(combo, CB_ADDSTRING, 0, label);
    }
    send(
        combo,
        CB_SETCURSEL,
        crate::desktop::feedback::selected() as usize,
        0,
    );
}

#[cfg(test)]
#[test]
#[ignore = "requires isolated Debug data directory and Win32"]
fn capture_combo_roundtrip() -> Result<()> {
    ensure!(
        cfg!(debug_assertions) && std::env::var_os("AGENTBRIDGE_DEV_DATA_DIR").is_some(),
        "Need isolated dev directory"
    );
    unsafe {
        let module: HINSTANCE = GetModuleHandleW(None)?.into();
        let window = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!("isolated capture settings"),
            WS_POPUP,
            0,
            0,
            400,
            200,
            None,
            None,
            Some(module),
            None,
        )?;
        let create = || {
            control(
                window,
                module,
                w!("COMBOBOX"),
                "",
                COMBO_STYLE,
                CAPTURE_MODE,
            )
        };
        let combo = create()?;
        init_capture_choice(combo);
        assert_eq!(send(combo, CB_GETCOUNT, 0, 0), 3);
        assert_eq!(send(combo, CB_GETCURSEL, 0, 0), 1);
        for index in [0, 2, 1] {
            send(combo, CB_SETCURSEL, index, 0);
            crate::desktop::feedback::save_mode(send(combo, CB_GETCURSEL, 0, 0) as usize)?;
            let restored = create()?;
            init_capture_choice(restored);
            assert_eq!(send(restored, CB_GETCURSEL, 0, 0), index as isize);
            DestroyWindow(restored)?;
        }
        DestroyWindow(window)?;
    }
    Ok(())
}

fn visible(window: HWND, visible: bool) {
    let _ = unsafe { ShowWindow(window, if visible { SW_SHOWNA } else { SW_HIDE }) };
}

pub(crate) fn control(
    parent: HWND,
    module: HINSTANCE,
    class: PCWSTR,
    text: &str,
    style: u32,
    id: u16,
) -> Result<HWND> {
    let tab_stop = if unsafe { class.as_wide() == w!("STATIC").as_wide() } {
        WINDOW_STYLE::default()
    } else {
        WS_TABSTOP
    };
    let text = utf16(text);
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            PCWSTR(text.as_ptr()),
            WS_CHILD | WS_VISIBLE | tab_stop | WINDOW_STYLE(style),
            0,
            0,
            0,
            0,
            Some(parent),
            Some(HMENU(id as usize as *mut _)),
            Some(module),
            None,
        )
    }?;
    if unsafe { class.as_wide() == w!("COMBOBOX").as_wide() } {
        let _ = unsafe { SetWindowTheme(hwnd, w!("DarkMode_CFD"), PCWSTR::null()) };
    }
    Ok(hwnd)
}

pub(crate) fn send(hwnd: HWND, message: u32, w: usize, l: isize) -> isize {
    unsafe { SendMessageW(hwnd, message, Some(WPARAM(w)), Some(LPARAM(l))).0 }
}

pub(crate) fn ptr<T>(value: &T) -> isize {
    (value as *const T) as isize
}

pub(crate) fn send_text(hwnd: HWND, message: u32, w: usize, text: &str) {
    let text = utf16(text);
    send(hwnd, message, w, text.as_ptr() as isize);
}

pub(crate) fn read(hwnd: HWND) -> String {
    let mut text = vec![0; unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize + 1];
    let read = unsafe { GetWindowTextW(hwnd, &mut text) }.max(0) as usize;
    String::from_utf16_lossy(&text[..read])
}

pub(crate) fn utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

pub(crate) fn scale(value: i32, dpi: i32) -> i32 {
    (value * dpi + 48) / 96
}
