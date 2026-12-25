use super::*;
use std::{
    cell::{Cell, RefCell},
    sync::{Arc, mpsc},
    time::Instant,
};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Gdi::{COLOR_WINDOW, DEFAULT_GUI_FONT, GetStockObject, GetSysColorBrush},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::EM_SETLIMITTEXT, Input::KeyboardAndMouse::EnableWindow,
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

use crate::gui::{control, read, scale, send, utf16};
const CLASS: PCWSTR = w!("AgentBridgeRustSetupWindow");
const PAIRING_CLASS: PCWSTR = w!("AgentBridgeRustPairingWindow");
const TICK: usize = 1;
const INSTALL: u16 = 101;
const DOWNLOAD: u16 = 102;
const NGROK: u16 = 103;
const AUTH0: u16 = 104;
const COPY: u16 = 105;
const SAVE: u16 = 106;
const CHECK: u16 = 107;
const CHATGPT: u16 = 108;
const PAIR: u16 = 109;
const CONFIRM: u16 = 110;
const BROWSE: u16 = 111;
const COPY_PAIR: u16 = 112;
const DRAFT: u16 = 113;
const PREVIOUS: u16 = 114;
const NEXT: u16 = 115;
const NGROK_API: u16 = 116;
const AUTH0_API: u16 = 117;
const DOMAINS: u16 = 118;
const COPY_PAIR_SCOPE: u16 = 119;
const COPY_READ_SCOPE: u16 = 120;
const COPY_WRITE_SCOPE: u16 = 121;
const GRANT_FULL: u16 = 125;
const REVOKE: u16 = 126;
const AUTH0_HELP: u16 = 127;
const CHATGPT_HELP: u16 = 128;
const NGROK_TOKEN_HELP: u16 = 129;
const COPY_CHATGPT_URL: u16 = 130;
const AUTH0_ACCESS: u16 = 131;
const COPY_DEV_SCOPE: u16 = 132;
const AUTH0_CREATE: u16 = 133;
const NGROK_SIGNUP: u16 = 134;
const NGROK_DISCOVER: u16 = 135;
const COPY_GATEWAY: u16 = 136;
const AUTH0_SIGNUP: u16 = 137;
const AUTH0_CLIENT_CREATE: u16 = 138;
const AUTH0_CLIENT_GRANT: u16 = 139;
const COPY_CALLBACK: u16 = 140;
const COPY_CLIENT_ID: u16 = 141;
const COPY_PLUGIN_URL: u16 = 142;
const CHATGPT_CLIENT: u16 = 143;
const AUTH0_TOKEN_HELP: u16 = 145;
const FREE_LIMITS: u16 = 146;
const COPY_PAIR_URL: u16 = 147;
const RESTART_HOST: u16 = 148;
const STABLE_CALLBACK: u16 = 149;
const AUTH0_LIMITS: u16 = 150;
const PACK_CHECK: u16 = 151;
const PACK_REPAIR: u16 = 152;
const AUTH0_RENEWAL: u16 = 153;
const AUTH0_RENEWAL_HELP: u16 = 154;
const AUTH0_CLIENT_DASHBOARD: u16 = 155;
const PIN_MODE: u16 = 156;
const PIN_DESKTOP: u16 = 157;
const PIN_DEV: u16 = 158;
const PIN_COPY: u16 = 159;
const PIN_REDIRECT: u16 = 160;

thread_local! { static VIEW: RefCell<Option<View>> = const { RefCell::new(None) }; }

pub fn launch() -> Result<()> {
    Command::new(env::current_exe()?)
        .arg("setup")
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .context("Open AgentBridge Setup Wizard")?;
    Ok(())
}

pub fn launch_pairing(endpoint: &str) -> Result<()> {
    let endpoint = shared_profile::gateway_origin(endpoint)
        .context("Để ghép máy, nhập địa chỉ Gateway HTTPS gốc ở Tổng quan")?;
    if let Some(host) = load_host()?
        && host.origin()? == endpoint
    {
        return launch();
    }
    Command::new(env::current_exe()?)
        .args(["setup", "--pair", endpoint.as_str()])
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .context("Không mở được cửa sổ Ghép máy")?;
    Ok(())
}

pub fn run(pairing_endpoint: Option<&str>) -> Result<()> {
    crate::desktop::enable_physical_coordinates();
    let pairing_endpoint = pairing_endpoint
        .map(shared_profile::gateway_origin)
        .transpose()?;
    let class_name = if pairing_endpoint.is_some() {
        PAIRING_CLASS
    } else {
        CLASS
    };
    let lock = data::rust_data()
        .join("instance-locks")
        .join(if pairing_endpoint.is_some() {
            "pairing-window.lock"
        } else {
            "setup-wizard.lock"
        });
    let Some(_owner) = crate::lifecycle::try_lock(&lock)? else {
        if let Ok(window) = unsafe { FindWindowW(class_name, None) } {
            unsafe {
                let _ = ShowWindow(window, SW_RESTORE);
                let _ = SetForegroundWindow(window);
            }
        }
        return Ok(());
    };
    let module: HINSTANCE = unsafe { GetModuleHandleW(None)? }.into();
    let class = WNDCLASSW {
        hInstance: module,
        lpszClassName: class_name,
        lpfnWndProc: Some(proc),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
        hbrBackground: unsafe {
            windows::Win32::Graphics::Gdi::HBRUSH(GetSysColorBrush(COLOR_WINDOW).0)
        },
        ..Default::default()
    };
    ensure!(
        unsafe { RegisterClassW(&class) } != 0,
        "Could not register Setup Wizard"
    );
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() }.max(96) as i32;
    let window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class_name,
            if pairing_endpoint.is_some() {
                w!("AgentBridge Rust — Ghép máy")
            } else {
                w!("AgentBridge Rust — Self-host Setup")
            },
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            scale(792, dpi),
            scale(555, dpi),
            None,
            None,
            Some(module),
            None,
        )?
    };
    let view = match View::new(window, module, dpi, pairing_endpoint.as_ref()) {
        Ok(view) => view,
        Err(error) => {
            unsafe {
                let _ = DestroyWindow(window);
            }
            return Err(error);
        }
    };
    VIEW.with(|slot| *slot.borrow_mut() = Some(view));
    unsafe {
        let _ = SetTimer(Some(window), TICK, 350, None);
        let _ = ShowWindow(window, SW_SHOWNORMAL);
        let mut message = MSG::default();
        loop {
            let result = GetMessageW(&mut message, None, 0, 0).0;
            if result <= 0 {
                break;
            }
            if !IsDialogMessageW(window, &message).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
    VIEW.with(|slot| slot.borrow_mut().take());
    Ok(())
}

unsafe extern "system" fn proc(window: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match message {
        WM_TIMER if wp.0 == TICK => {
            update(View::tick);
            LRESULT(0)
        }
        WM_COMMAND if lp.0 != 0 && wp.0 >> 16 == BN_CLICKED as usize => {
            update(|view| {
                if let Err(error) = view.action(wp.0 as u16) {
                    view.status(&error.to_string());
                }
            });
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                let _ = KillTimer(Some(window), TICK);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, message, wp, lp) },
    }
}

fn open_auth0_guide() -> Result<()> {
    let exe = env::current_exe()?;
    let guide = exe
        .parent()
        .into_iter()
        .flat_map(Path::ancestors)
        .map(|dir| dir.join("docs/AUTH0-SETUP-VI.md"))
        .find(|file| file.is_file())
        .context("Thiếu hướng dẫn đi kèm. Mở docs/AUTH0-SETUP-VI.md trong repo.")?;
    let notepad =
        PathBuf::from(env::var_os("SystemRoot").context("Không tìm được thư mục Windows")?)
            .join("System32/notepad.exe");
    Command::new(notepad)
        .arg(guide)
        .spawn()
        .context("Mở hướng dẫn Auth0")?;
    Ok(())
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

enum Reply {
    Installed(Option<PathBuf>),
    Started(HostSettings),
    Checked(SetupStatus),
    Pairing(Arc<shared_profile::PendingPair>),
    Confirmed,
    NgrokDomain(Url),
    TunnelVerified(Draft),
    Auth0ClientCreated(String),
    Auth0ClientGranted,
    CallbackSuggested(Url),
    PackChecked(crate::setup_pack::Report),
    PackInstalled,
    Auth0Checked { offline: bool },
    Auth0Created,
    Auth0RenewalApplied,
}

struct View {
    window: HWND,
    endpoint: HWND,
    mcp_endpoint: HWND,
    issuer: HWND,
    ngrok: HWND,
    secret: HWND,
    pairing_code: HWND,
    confirm_code: HWND,
    feedback: HWND,
    pages: [Vec<HWND>; 6],
    pin_host: bool,
    pin_callback: HWND,
    pin_url: HWND,
    page: usize,
    progress: HWND,
    ngrok_api_token: HWND,
    auth0_api_token: HWND,
    client_token: HWND,
    callback: HWND,
    client_id: HWND,
    active_access: HWND,
    pack_report: HWND,
    pack_repairing: bool,
    hosted: bool,
    paired: bool,
    pending: Option<Arc<shared_profile::PendingPair>>,
    job: Option<mpsc::Receiver<Result<Reply>>>,
    check_again: Instant,
    refresh_until: Option<Instant>,
    public_ready: bool,
    blocked: bool,
    pairing_only: bool,
}

impl View {
    fn new(
        window: HWND,
        module: HINSTANCE,
        dpi: i32,
        pairing_endpoint: Option<&Url>,
    ) -> Result<Self> {
        let pairing_only = pairing_endpoint.is_some();
        let (mut draft, host) = if let Some(endpoint) = pairing_endpoint {
            (
                Draft {
                    public_origin: endpoint.to_string(),
                    ..Draft::default()
                },
                None,
            )
        } else {
            (load_draft()?, load_host()?)
        };
        if let Some(saved) = &host {
            draft.public_origin.clone_from(&saved.public_origin);
            draft.issuer.clone_from(&saved.issuer);
            draft.ngrok.clone_from(&saved.ngrok);
        }
        let pin_host = host.as_ref().is_some_and(|h| h.pin_device.is_some());
        let client = load_client_setup(host.as_ref().filter(|_| !pin_host))?;
        let section = Cell::new(None::<usize>);
        let pages = RefCell::new(std::array::from_fn::<_, 6, _>(|_| Vec::new()));
        let make = |class, text: &str, style, id, x, y, width, height| -> Result<HWND> {
            let child = control(window, module, class, text, style, id)?;
            unsafe {
                MoveWindow(
                    child,
                    scale(x, dpi),
                    scale(y, dpi),
                    scale(width, dpi),
                    scale(height, dpi),
                    true,
                )?;
            }
            send(
                child,
                WM_SETFONT,
                unsafe { GetStockObject(DEFAULT_GUI_FONT).0 as usize },
                1,
            );
            if let Some(section) = section.get() {
                pages.borrow_mut()[section].push(child);
            }
            Ok(child)
        };
        let label = |text, x, y, width, height| make(w!("STATIC"), text, 0, 0, x, y, width, height);
        let button = |text, id, x, y, width| make(w!("BUTTON"), text, 0, id, x, y, width, 27);
        let field = |text: &str, style, id, x, y, width| {
            let hwnd = make(
                w!("EDIT"),
                text,
                WS_BORDER.0 | ES_AUTOHSCROLL as u32 | style,
                id,
                x,
                y,
                width,
                24,
            )?;
            send(hwnd, EM_SETLIMITTEXT, 2048, 0);
            Ok::<_, anyhow::Error>(hwnd)
        };
        let progress = label("", 18, 15, 742, 23)?;
        section.set(Some(0));
        label(
            "1. Đăng ký và xác minh tài khoản ngrok của bạn. Free cấp một dev domain HTTPS; hạn mức 1 GB dữ liệu ra và 20.000 HTTP requests/tháng. Gateway chạy trên máy Windows.",
            18,
            51,
            742,
            35,
        )?;
        button("Đăng ký ngrok", NGROK_SIGNUP, 18, 89, 149)?;
        button("Giới hạn Free", FREE_LIMITS, 174, 89, 130)?;
        button("Cài ngrok qua WinGet", INSTALL, 311, 89, 176)?;
        button("Tải ngrok chính thức", DOWNLOAD, 495, 89, 174)?;
        let detected = if draft.ngrok.as_os_str().is_empty() {
            find_ngrok().unwrap_or_default()
        } else {
            draft.ngrok.clone()
        };
        label("ngrok.exe", 18, 135, 165, 20)?;
        let ngrok = field(
            &detected.to_string_lossy(),
            ES_READONLY as u32,
            201,
            185,
            130,
            460,
        )?;
        button("Chọn tệp…", BROWSE, 653, 128, 106)?;
        label(
            "2. Mở Your Authtoken sau khi đăng nhập. Dán agent authtoken rồi chọn Tìm URL và kiểm tra.",
            18,
            165,
            742,
            24,
        )?;
        label("Agent authtoken", 18, 203, 165, 20)?;
        let secret = field("", ES_PASSWORD as u32, 204, 185, 198, 460)?;
        button("Mở Authtoken", NGROK, 653, 196, 106)?;
        label(
            "3. Để trống URL để dùng dev domain được cấp. Bạn cũng có thể dán URL trong Dashboard → Domains.",
            18,
            232,
            742,
            24,
        )?;
        label("URL Gateway HTTPS", 18, 269, 165, 20)?;
        let endpoint = field(&draft.public_origin, 0, 202, 185, 264, 460)?;
        button("Mở Domains", DOMAINS, 653, 262, 106)?;
        button("Tìm URL và kiểm tra", NGROK_DISCOVER, 18, 300, 170)?;
        button("Sao chép Gateway", COPY_GATEWAY, 196, 300, 156)?;
        button("Sao chép URL /mcp", COPY_PLUGIN_URL, 600, 300, 159)?;
        let preview = origin(&draft.public_origin).and_then(|url| Ok(url.join("mcp")?));
        let mcp_endpoint = field(
            preview.as_ref().map_or("", Url::as_str),
            ES_READONLY as u32,
            213,
            360,
            302,
            231,
        )?;
        label(
            "Tùy chọn · Dùng token ngrok có domains:read cho Cloud API. Ô này dùng token API riêng.",
            18,
            342,
            742,
            27,
        )?;
        label("Token Cloud API", 18, 384, 165, 20)?;
        let ngrok_api_token = field("", ES_PASSWORD as u32, 207, 185, 378, 340)?;
        button("Tra domain qua API", NGROK_API, 535, 376, 140)?;
        button("Quyền API", NGROK_TOKEN_HELP, 683, 376, 76)?;

        section.set(Some(1));
        label(
            "Dùng Auth0 bên dưới hoặc chọn OAuth/PIN độc lập bên phải.",
            18, 54, 510, 30,
        )?;
        button("OAuth/PIN (không Auth0)", PIN_MODE, 535, 49, 224)?;
        button("Đăng ký Auth0", AUTH0_SIGNUP, 18, 86, 143)?;
        button("Auth0 Dashboard", AUTH0, 169, 86, 150)?;
        button("Sao chép URL /mcp", COPY, 327, 86, 161)?;
        button("Hướng dẫn tiếng Việt", AUTH0_HELP, 496, 86, 159)?;
        button("Gói Auth0", AUTH0_LIMITS, 663, 86, 96)?;
        label(
            "2. Applications → APIs → Create API. Đặt tên AgentBridge, dán URL /mcp vào Identifier, chọn RS256. Trong Permissions, thêm từng scope dưới đây.",
            18,
            123,
            742,
            36,
        )?;
        button("Sao chép devices:pair", COPY_PAIR_SCOPE, 18, 166, 164)?;
        button("Sao chép files:read", COPY_READ_SCOPE, 190, 166, 156)?;
        button("Sao chép files:write", COPY_WRITE_SCOPE, 354, 166, 164)?;
        button("Sao chép dev:execute", COPY_DEV_SCOPE, 526, 166, 166)?;
        label(
            "3. Bắt buộc trên Dashboard: Settings → Advanced → Resource Parameter Compatibility Profile → Compatibility. Tạo người dùng thử hoặc bật Connection sẽ dùng để đăng nhập.",
            18,
            203,
            742,
            43,
        )?;
        label("Domain/issuer Auth0", 18, 261, 165, 20)?;
        let issuer = field(&draft.issuer, 0, 203, 185, 256, 574)?;
        label(
            "Tùy chọn · Management API token với read:resource_servers để kiểm tra hoặc create:resource_servers để tạo API và bốn scope.",
            18,
            293,
            742,
            35,
        )?;
        label("Management API token", 18, 346, 165, 20)?;
        let auth0_api_token = field("", ES_PASSWORD as u32, 208, 185, 341, 303)?;
        send(auth0_api_token, EM_SETLIMITTEXT, 8192, 0);
        button("Kiểm tra API", AUTH0_API, 496, 339, 112)?;
        button("Tạo API mới…", AUTH0_CREATE, 616, 339, 143)?;
        button("Lưu nháp công khai", DRAFT, 18, 391, 174)?;
        button("Quyền API Auth0", AUTH0_TOKEN_HELP, 200, 391, 154)?;
        button("Xác nhận, lưu và chạy", SAVE, 585, 391, 174)?;

        section.set(Some(2));
        label(
            "1. Trong ChatGPT web, bắt đầu tạo plugin MCP bằng URL bên dưới. Chọn OAuth với Client ID đã đăng ký nếu workspace hỗ trợ. Sao chép đúng callback ChatGPT hiển thị.",
            18,
            53,
            742,
            42,
        )?;
        button("Mở ChatGPT", CHATGPT_CLIENT, 18, 102, 130)?;
        button("Sao chép URL /mcp", COPY_CHATGPT_URL, 156, 102, 164)?;
        button("Auth0 Applications", AUTH0_CLIENT_DASHBOARD, 328, 102, 166)?;
        button("Tìm callback ổn định", STABLE_CALLBACK, 502, 102, 170)?;
        label("Callback từ ChatGPT", 18, 150, 165, 20)?;
        let callback = field(&client.callback, 0, 210, 185, 143, 424)?;
        button("Sao chép callback", COPY_CALLBACK, 617, 141, 142)?;
        label(
            "2. Thủ công: Auth0 → Applications → Create Application → Single Page. Dùng Authorization Code + PKCE, phương thức token None, dán callback vào Allowed Callback URLs.",
            18,
            181,
            742,
            41,
        )?;
        label("Client ID Auth0", 18, 237, 165, 20)?;
        let client_id = field(&client.client_id, 0, 211, 185, 231, 424)?;
        button("Sao chép Client ID", COPY_CLIENT_ID, 617, 229, 142)?;
        label(
            "3. API → Application Access → User-Delegated Access → cấp bốn scope cho ứng dụng. Bật Connection trong Auth0. Quay lại ChatGPT, nhập Client ID và hoàn tất OAuth.",
            18,
            268,
            742,
            43,
        )?;
        label(
            "API tùy chọn · Tạo/cấp scope cần create:clients hoặc create:client_grants. Preset 60 ngày cần quyền đọc và cập nhật API + client.",
            18,
            324,
            742,
            30,
        )?;
        label("Management API token", 18, 362, 165, 20)?;
        let client_token = field("", ES_PASSWORD as u32, 212, 185, 356, 574)?;
        send(client_token, EM_SETLIMITTEXT, 8192, 0);
        button("Tạo OAuth client…", AUTH0_CLIENT_CREATE, 18, 392, 173)?;
        button("Cấp bốn scope…", AUTH0_CLIENT_GRANT, 199, 392, 162)?;
        button("Áp dụng 60 ngày…", AUTH0_RENEWAL, 369, 392, 155)?;
        button("Checklist 60 ngày", AUTH0_RENEWAL_HELP, 532, 392, 154)?;

        section.set(Some(3));
        label(
            if pairing_only {
                "1. Mở AgentBridge Shared trong ChatGPT và đăng nhập OAuth bằng tài khoản muốn ghép với máy này."
            } else {
                "1. Hoàn tất đăng nhập OAuth trong ChatGPT web. Full MCP cần workspace Business, Enterprise hoặc Edu và quyền tạo plugin MCP. Đăng nhập bằng người dùng Auth0 được phép."
            },
            18,
            54,
            742,
            49,
        )?;
        button("Mở ChatGPT", CHATGPT, 18, 110, 130)?;
        button("Hướng dẫn plugin", CHATGPT_HELP, 156, 110, 147)?;
        button("Sao chép URL /mcp", COPY_PAIR_URL, 311, 110, 165)?;
        if let Some(endpoint) = pairing_endpoint {
            label(endpoint.as_str(), 18, 145, 742, 20)?;
        }
        label(
            "2. Tạo mã ghép rồi gọi device_pair trong ChatGPT. Mã ghép có hạn 5 phút.",
            18,
            170,
            742,
            22,
        )?;
        button("Tạo mã ghép", PAIR, 18, 201, 143)?;
        let pairing_code = field("", ES_READONLY as u32, 205, 169, 202, 435)?;
        button("Sao chép mã", COPY_PAIR, 612, 201, 147)?;
        label("Mã xác nhận từ ChatGPT", 18, 255, 165, 20)?;
        let confirm_code = field("", ES_PASSWORD as u32, 206, 185, 250, 389)?;
        button("Xác nhận ghép máy", CONFIRM, 582, 248, 177)?;
        label(
            if pairing_only {
                "3. Sau khi xác nhận, xem trạng thái ở trang Tổng quan hoặc gọi device_list trong ChatGPT."
            } else {
                "3. Khi agent online, gọi device_list để kiểm tra. Bạn có thể thử đọc hello.txt trước khi bật Full Access."
            },
            18,
            300,
            742,
            44,
        )?;

        section.set(Some(4));
        label(
            "Full Access cho tài khoản OAuth đã ghép dùng toàn bộ công cụ Windows được cấu hình hỗ trợ, gồm tệp, desktop, ứng dụng và PowerShell. Tùy cấu hình, plugin cũng có thể gọi công cụ trình duyệt và MCP ngoài.",
            18,
            54,
            742,
            63,
        )?;
        let active_access = label("", 18, 134, 742, 40)?;
        button("Bật Full Access…", GRANT_FULL, 18, 184, 184)?;
        button("Về quyền tệp mẫu", REVOKE, 210, 184, 172)?;
        button("Kiểm tra từng provider", PACK_CHECK, 18, 226, 180)?;
        button("Sửa/Cài Full Pack…", PACK_REPAIR, 206, 226, 169)?;
        button("Auth0 Dashboard", AUTH0_ACCESS, 383, 226, 156)?;
        let pack_report = label(
            "Full Pack gồm 94 tool tích hợp và 87 tool external. Chọn Kiểm tra từng provider để đếm tool đang có.",
            18,
            267,
            742,
            65,
        )?;
        label(
            "GitHub cần token riêng cho thao tác ghi, kho riêng và tìm code. Sau khi sửa pack, đợi agent kết nối lại rồi làm mới tool list trong ChatGPT.",
            18,
            345,
            742,
            48,
        )?;

        section.set(Some(5));
        label("1. Chủ máy chọn quyền và xác nhận ghép Windows này. Mỗi ứng dụng cần được duyệt bằng PIN một lần, có hiệu lực 120 giây. Không chia sẻ PIN qua chat.",18,52,742,46)?;
        button("Ghép và chạy · Desktop", PIN_DESKTOP,18,104,322)?;
        button(if cfg!(feature = "dev-execution") { "Desktop, tệp, PowerShell và execute" } else { "Ghép và chạy · Desktop, tệp và PowerShell" }, PIN_DEV,350,104,409)?;
        label("2. Dùng URL dưới đây với OAuth (DCR + PKCE S256) trong ChatGPT web hoặc Muse.",18,159,742,38)?;
        let pin_url = field("", ES_READONLY as u32, 215, 18, 201, 556)?;
        button("Sao chép URL", PIN_COPY,585,198,174)?;
        label("3. Nếu Gemini hoặc ChatGPT cấp URI chuyển hướng riêng, dán URI từ ứng dụng vào đây. Chỉ duyệt khi đúng ứng dụng của bạn, rồi kết nối lại.",18,247,742,44)?;
        let pin_callback = field("",0,216,18,295,556)?;
        button("Duyệt redirect", PIN_REDIRECT,585,292,174)?;
        label("4. Mở AgentBridge từ khay hệ thống → Cấu hình. Đối chiếu mã yêu cầu, lấy PIN rồi nhập trên trang OAuth đúng tên miền. Có thể thu hồi phiên tại cùng vị trí.",18,348,742,60)?;
        section.set(None);
        button("Quay lại", PREVIOUS, 18, 436, 112)?;
        button("Kiểm tra kết nối", CHECK, 138, 436, 152)?;
        button("Chạy lại Gateway", RESTART_HOST, 298, 436, 151)?;
        button("Tiếp tục", NEXT, 647, 436, 112)?;
        let feedback = label("Chọn một bước để bắt đầu.", 18, 472, 742, 44)?;
        let profile = shared_profile::Profile::load()?;
        let paired = profile
            .as_ref()
            .is_some_and(|profile| pairing_only || profile.setup_workspace.is_some() || host.as_ref().and_then(|h| h.pin_device.as_ref()) == Some(&profile.device_id));

        let mut view = Self {
            window,
            endpoint,
            mcp_endpoint,
            issuer,
            ngrok,
            secret,
            pairing_code,
            confirm_code,
            feedback,
            pages: pages.into_inner(),
            pin_host, pin_callback, pin_url,
            page: if pairing_only { 3 } else { 0 },
            progress,
            ngrok_api_token,
            auth0_api_token,
            client_token,
            callback,
            client_id,
            active_access,
            pack_report,
            pack_repairing: false,
            hosted: host.is_some(),
            paired,
            pending: None,
            job: None,
            check_again: Instant::now(),
            refresh_until: None,
            public_ready: pairing_only,
            blocked: !pairing_only
                && (data::rust_data().join("shared-host.json").exists()
                    || pin_host && !paired
                    || !pin_host && profile
                        .as_ref()
                        .is_some_and(|profile| profile.setup_workspace.is_none())),
            pairing_only,
        };
        if pairing_only {
            if let Some(profile) = profile {
                view.status(&format!(
                    "Máy đã ghép với {}. Xem tài khoản đã ghép trong Tổng quan.",
                    profile.gateway_url
                ));
            } else {
                view.status("Chọn Tạo mã ghép để bắt đầu.");
            }
        } else if view.blocked {
            view.status("Tìm thấy cấu hình self-host hoặc pairing cũ. Wizard không thay thế; dùng Windows user riêng để thiết lập mới.");
        } else {
            view.page = if pin_host { 5 } else { draft.resume_page(host.is_some(), paired) };
            if host.is_some() {
                view.refresh_until = Some(Instant::now() + Duration::from_secs(120));
            } else if view.page == 1 {
                view.status(
                    "Đã khôi phục URL ngrok và authtoken được Windows bảo vệ. Chọn OAuth/PIN hoặc Auth0.",
                );
            }
        }
        if !pairing_only && !pin_host {
            view.describe_access();
        }
        view.show_page();
        Ok(view)
    }

    fn draft(&self) -> Draft {
        Draft {
            public_origin: read(self.endpoint),
            issuer: read(self.issuer),
            ngrok: PathBuf::from(read(self.ngrok).trim()),
            verified_tunnel_token: None,
        }
    }

    fn show_page(&self) {
        let titles = [
            "Kết nối ngrok",
            "Chọn OAuth/PIN hoặc Auth0",
            "OAuth client cho ChatGPT",
            "Kết nối ChatGPT và ghép máy",
            "Full Access trên Windows",
        ];
        let title = if self.pairing_only {
            for id in [PREVIOUS, CHECK, RESTART_HOST, NEXT] {
                if let Ok(control) = unsafe { GetDlgItem(Some(self.window), id as i32) } {
                    unsafe {
                        let _ = ShowWindow(control, SW_HIDE);
                    }
                }
            }
            titles[3].to_owned()
        } else if self.page == 5 {
            set(self.pin_url, &origin(&read(self.endpoint)).map(|u| format!("{}pin/mcp",u)).unwrap_or_default());
            "OAuth/PIN độc lập · Ghép máy cục bộ".to_owned()
        } else {
            format!(
                "Bước {} / {}   ·   {}",
                self.page + 1,
                titles.len(),
                titles[self.page]
            )
        };
        set(self.progress, &title);
        for (index, controls) in self.pages.iter().enumerate() {
            for control in controls {
                unsafe {
                    let _ =
                        ShowWindow(*control, if index == self.page { SW_SHOW } else { SW_HIDE });
                }
            }
        }
        self.buttons();
    }

    fn show_origin(&self, value: &str) {
        set(self.endpoint, value);
        if let Ok(mcp) = origin(value).and_then(|url| Ok(url.join("mcp")?)) {
            set(self.mcp_endpoint, mcp.as_str());
        }
    }

    fn describe_access(&self) {
        let full = shared_profile::Profile::load()
            .ok()
            .flatten()
            .is_some_and(|profile| {
                full_access_device(&access_path()).as_deref() == Some(&profile.device_id)
            });
        let status = if full {
            "Full Access đang bật cho thiết bị đã ghép."
        } else {
            "Hiện chỉ cấp quyền đọc tệp mẫu hello.txt."
        };
        set(self.active_access, &status);
    }

    fn confirm(&self, title: PCWSTR, message: &str) -> bool {
        let message = utf16(message);
        unsafe {
            MessageBoxW(
                Some(self.window),
                PCWSTR(message.as_ptr()),
                title,
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
            ) == IDYES
        }
    }

    fn status(&self, message: &str) {
        set(self.feedback, message);
    }

    fn buttons(&self) {
        for id in [
            PIN_MODE, PIN_DEV, PIN_DESKTOP, PIN_COPY, PIN_REDIRECT,
            INSTALL,
            SAVE,
            CHECK,
            RESTART_HOST,
            PAIR,
            CONFIRM,
            BROWSE,
            DRAFT,
            COPY_PAIR,
            PREVIOUS,
            NEXT,
            NGROK_API,
            NGROK_DISCOVER,
            AUTH0_CLIENT_CREATE,
            AUTH0_CLIENT_GRANT,
            AUTH0_RENEWAL,
            STABLE_CALLBACK,
            AUTH0_API,
            AUTH0_CREATE,
            GRANT_FULL,
            REVOKE,
            PACK_CHECK,
            PACK_REPAIR,
        ] {
            let enabled = match id {
                PIN_MODE | PIN_DEV | PIN_DESKTOP => !self.blocked && !self.hosted && self.job.is_none(),
                PIN_COPY | PIN_REDIRECT => self.pin_host && !self.blocked && self.job.is_none(),
                PREVIOUS => !self.pin_host && self.page > 0 && self.job.is_none(),
                NEXT => self.page < 4 && self.job.is_none(),
                PAIR => {
                    !self.blocked
                        && self.public_ready
                        && !self.paired
                        && self.pending.is_none()
                        && self.job.is_none()
                }
                CONFIRM | COPY_PAIR => self.pending.is_some() && self.job.is_none(),
                AUTH0_CLIENT_CREATE | AUTH0_CLIENT_GRANT | AUTH0_RENEWAL | STABLE_CALLBACK
                | CHECK | RESTART_HOST => !self.blocked && self.hosted && self.job.is_none(),
                GRANT_FULL => !self.blocked && self.paired && self.job.is_none(),
                REVOKE => !self.blocked && self.paired && self.job.is_none(),
                _ => !self.blocked && self.job.is_none(),
            };
            if let Ok(hwnd) = unsafe { GetDlgItem(Some(self.window), id as i32) } {
                unsafe {
                    let _ = EnableWindow(hwnd, enabled);
                }
            }
        }
    }

    fn start(&mut self, task: impl Future<Output = Result<Reply>> + Send + 'static) {
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(anyhow::Error::from)
                .and_then(|runtime| runtime.block_on(task));
            let _ = send.send(result);
        });
        self.job = Some(receive);
        self.buttons();
    }

    fn open_auth0_page(&self, page: &str) -> Result<()> {
        let mut url = Url::parse("https://manage.auth0.com/dashboard/")?;
        if let Ok(issuer) = auth0_issuer(&read(self.issuer))
            && let Some(domain) = issuer
                .host_str()
                .and_then(|host| host.strip_suffix(".auth0.com"))
        {
            let (tenant, region) = domain.split_once('.').unwrap_or((domain, "us"));
            let dns_label = |value: &str| {
                !value.is_empty()
                    && value.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                    })
            };
            if dns_label(tenant) && dns_label(region) {
                url.path_segments_mut()
                    .expect("HTTPS dashboard URL")
                    .pop_if_empty()
                    .extend([region, tenant, page]);
            }
        }
        crate::gui_pages::shell_open(url.as_str())
    }

    fn action(&mut self, id: u16) -> Result<()> {
        match id {
            DOWNLOAD => return crate::gui_pages::shell_open("https://ngrok.com/download/windows"),
            FREE_LIMITS => {
                return crate::gui_pages::shell_open(
                    "https://ngrok.com/docs/pricing-limits/free-plan-limits",
                );
            }
            NGROK_SIGNUP => {
                return crate::gui_pages::shell_open("https://dashboard.ngrok.com/signup");
            }
            AUTH0_SIGNUP => return crate::gui_pages::shell_open("https://auth0.com/signup"),
            AUTH0_LIMITS => return crate::gui_pages::shell_open("https://auth0.com/pricing"),
            AUTH0_TOKEN_HELP => {
                return crate::gui_pages::shell_open(
                    "https://auth0.com/docs/secure/tokens/access-tokens/management-api-access-tokens",
                );
            }
            AUTH0_CLIENT_DASHBOARD => return self.open_auth0_page("applications"),
            NGROK => {
                return crate::gui_pages::shell_open(
                    "https://dashboard.ngrok.com/get-started/your-authtoken",
                );
            }
            DOMAINS => return crate::gui_pages::shell_open("https://dashboard.ngrok.com/domains"),
            NGROK_TOKEN_HELP => {
                return crate::gui_pages::shell_open("https://ngrok.com/docs/iam/access-tokens");
            }
            AUTH0 => return self.open_auth0_page("apis"),
            AUTH0_ACCESS => {
                return crate::gui_pages::shell_open("https://manage.auth0.com/dashboard");
            }
            AUTH0_HELP => return open_auth0_guide(),
            AUTH0_RENEWAL_HELP => {
                self.status("60 ngày là giới hạn cấu hình Auth0. Cần xác minh ChatGPT xin offline_access và refresh thật.");
                return open_auth0_guide();
            }
            CHATGPT | CHATGPT_CLIENT => {
                return crate::gui_pages::shell_open("https://chatgpt.com/");
            }
            CHATGPT_HELP => {
                return crate::gui_pages::shell_open(
                    "https://help.openai.com/en/articles/12584461-connecting-custom-mcp-servers-in-chatgpt",
                );
            }
            PREVIOUS | NEXT => {
                if self.pin_host || self.job.is_some() || self.pairing_only { return Ok(()) }
                let next = if self.page == 5 && id == PREVIOUS { 1 } else if id == NEXT {
                    self.page + 1
                } else {
                    self.page.saturating_sub(1)
                };
                if next < 5 {
                    self.page = next;
                    self.show_page();
                }
                return Ok(());
            }
            COPY_PAIR_SCOPE | COPY_READ_SCOPE | COPY_WRITE_SCOPE | COPY_DEV_SCOPE => {
                let scope = match id {
                    COPY_PAIR_SCOPE => "devices:pair",
                    COPY_READ_SCOPE => "files:read",
                    COPY_WRITE_SCOPE => "files:write",
                    _ => "dev:execute",
                };
                arboard::Clipboard::new()?.set_text(scope)?;
                self.status(&format!("Đã sao chép {scope}."));
                return Ok(());
            }
            COPY_CALLBACK | COPY_CLIENT_ID => {
                let value = if id == COPY_CALLBACK {
                    provider::chatgpt_callback(&read(self.callback))?.to_string()
                } else {
                    provider::valid_client_id(&read(self.client_id))?.to_owned()
                };
                if !self.blocked
                    && self.job.is_none()
                    && let Some(host) = load_host()?
                {
                    let mut state = load_client_setup(Some(&host))?;
                    state.issuer = host.issuer;
                    state.audience = origin(&host.public_origin)?.join("mcp")?.to_string();
                    if id == COPY_CALLBACK {
                        state.callback = value.clone();
                    } else {
                        state.client_id = value.clone();
                    }
                    save_client_setup(&state)?;
                }
                arboard::Clipboard::new()?.set_text(value)?;
                self.status(if id == COPY_CALLBACK {
                    "Đã sao chép callback."
                } else {
                    "Đã sao chép Client ID."
                });
                return Ok(());
            }
            COPY_GATEWAY => {
                arboard::Clipboard::new()?.set_text(origin(&read(self.endpoint))?.to_string())?;
                self.status("Đã sao chép URL Gateway HTTPS.");
                return Ok(());
            }
            COPY | COPY_CHATGPT_URL | COPY_PLUGIN_URL | COPY_PAIR_URL => {
                let base = if self.pairing_only {
                    shared_profile::gateway_origin(&read(self.endpoint))?
                } else if matches!(id, COPY_CHATGPT_URL | COPY_PAIR_URL) {
                    load_host()?
                        .context("Lưu và chạy Gateway trước khi sao chép URL kết nối ChatGPT.")?
                        .origin()?
                } else {
                    origin(&read(self.endpoint))?
                };
                let mcp = base.join("mcp")?;
                if matches!(id, COPY | COPY_PLUGIN_URL) {
                    set(self.mcp_endpoint, mcp.as_str());
                }
                arboard::Clipboard::new()?.set_text(mcp.to_string())?;
                self.status("Đã sao chép URL /mcp.");
                return Ok(());
            }
            _ => {}
        }
        if self.job.is_some() || self.blocked {
            return Ok(());
        }
        if self.pin_host && !matches!(id, PIN_COPY | PIN_REDIRECT | CHECK | RESTART_HOST) {
            return Ok(());
        }
        match id {
            PIN_MODE if !self.hosted && !self.pairing_only && self.page == 1 => {
                self.page = 5;
                self.show_page();
            }
            PIN_COPY if self.pin_host => {
                arboard::Clipboard::new()?.set_text(read(self.pin_url))?;
                self.status("Đã sao chép URL /pin/mcp.");
            }
            PIN_REDIRECT if self.pin_host => {
                let uri = read(self.pin_callback).trim().to_owned();
                let list = local_pin::callbacks(&uri)?;
                if self.confirm(w!("Cho phép chuyển hướng OAuth"), &format!(
                    "Chỉ duyệt các URI chính xác của ứng dụng bạn đang kết nối.\n{}", list.join("\n"))) {
                    local_pin::approve_callback(&file("pin-only/redirects.json"), &uri)?;
                    self.status("Đã lưu redirect. Kết nối lại ứng dụng, không cần khởi động lại.");
                }
            }
            PIN_DESKTOP | PIN_DEV if self.page == 5 && !self.hosted && !self.pairing_only => {
                let draft = self.draft();
                let public = origin(&draft.public_origin)?;
                let approval = if id == PIN_DEV {
                    #[cfg(feature = "dev-execution")]
                    let choice = local_pin::Approval::DevelopmentWithBatch;
                    #[cfg(not(feature = "dev-execution"))]
                    let choice = local_pin::Approval::Development;
                    choice
                } else {
                    local_pin::Approval::Desktop
                };
                let rights = crate::shared::preset_rights(id == PIN_DEV, id == PIN_DEV && cfg!(feature = "dev-execution"));
                if self.confirm(w!("Chủ máy xác nhận ghép và cấp quyền"), &format!(
                    "Tạo chủ máy cục bộ và ghép Windows này với {public}pin/mcp qua ngrok?\nCác phiên được bạn duyệt PIN sẽ có {} Chỉ đồng ý nếu bạn là chủ máy và kiểm soát tên miền này.\nngrok: {}",rights,draft.ngrok.display())) {
                    self.start(async move {
                        ngrok_config()?;
                        let host = local_pin::install(&data::rust_data(), &draft, approval)?;
                        start_host(&host)?;
                        Ok(Reply::Started(host))
                    });
                }
            }
            PACK_CHECK => {
                self.status("Đang kiểm tra catalog theo từng provider…");
                self.start(async { Ok(Reply::PackChecked(crate::setup_pack::inspect().await?)) });
            }
            PACK_REPAIR => {
                if self.confirm(w!("Sửa hoặc cài Full Pack"), "Cài hoặc sửa các dependency còn thiếu? Cần khoảng 50 MiB nếu đã có trình duyệt, Git và PowerShell 7, tối đa khoảng 450 MiB nếu thiếu các thành phần này.") {
                    self.pack_repairing = true;
                    set(self.pack_report, "Đang kiểm tra dependency đã cài…");
                    self.status("Đang chuẩn bị Full Pack…");
                    self.start(async {
                        crate::setup_pack::install().await?;
                        Ok(Reply::PackInstalled)
                    });
                }
            }
            STABLE_CALLBACK => {
                let host = load_host()?.context("Lưu và chạy Gateway trước khi kiểm tra callback.")?;
                let issuer = auth0_issuer(&host.issuer)?;
                self.status("Đang kiểm tra issuer có hỗ trợ callback ổn định của ChatGPT…");
                self.start(async move { Ok(Reply::CallbackSuggested(provider::discover_callback(&issuer).await?)) });
            }
            RESTART_HOST => {
                let host = load_host()?.context("Xác nhận, lưu và chạy ở bước Auth0 trước.")?;
                start_host(&host)?;
                self.public_ready = false;
                self.check_again = Instant::now();
                self.refresh_until = Some(Instant::now() + Duration::from_secs(120));
                self.status("Đang khởi động cấu hình Gateway đã lưu…");
            }
            NGROK_DISCOVER => {
                let draft = self.draft();
                let token = read_sensitive(self.secret);
                set(self.secret, "");
                self.status("Đang tìm ngrok, cài bằng WinGet nếu thiếu, rồi thử tunnel HTTPS tới health endpoint của wizard…");
                self.start(async move { Ok(Reply::TunnelVerified(prepare_tunnel(draft, token).await?)) });
            }
            NGROK_API => {
                let endpoint = read(self.endpoint);
                let token = read_sensitive(self.ngrok_api_token);
                set(self.ngrok_api_token, "");
                self.status("Đang kiểm tra domain qua API ngrok…");
                self.start(async move {
                    Ok(Reply::NgrokDomain(
                        provider::ngrok_domain(&endpoint, token).await?,
                    ))
                });
            }
            AUTH0_CREATE => {
                let draft = self.draft();
                let token = read_sensitive(self.auth0_api_token);
                set(self.auth0_api_token, "");
                let issuer = auth0_issuer(&draft.issuer)?;
                let audience = origin(&draft.public_origin)?.join("mcp")?;
                if self.confirm(w!("Xác nhận tạo Auth0 API"), &format!(
                    "Tạo API mới trong tenant {issuer} với Identifier {audience}?\r\n\r\nScope: devices:pair, files:read, files:write và dev:execute. Sau khi tạo, cấp quyền User-Delegated Access cho OAuth client ở bước tiếp theo."
                )) {
                    self.status("Đang tạo API RS256 qua Auth0 Management API…");
                    self.start(async move {
                        provider::create_auth0_api(issuer.as_str(), &audience, token).await?;
                        Ok(Reply::Auth0Created)
                    });
                }
            }
            AUTH0_API => {
                let token = read_sensitive(self.auth0_api_token);
                set(self.auth0_api_token, "");
                let draft = self.draft();
                self.status("Đang kiểm tra Identifier, RS256 và scope qua Auth0 Management API…");
                self.start(async move {
                    let offline =
                        provider::auth0_api(&draft.issuer, &draft.public_origin, token)
                            .await?;
                    Ok(Reply::Auth0Checked { offline })
                });
            }
            AUTH0_RENEWAL => {
                let token = read_sensitive(self.client_token);
                set(self.client_token, "");
                let host = load_host()?.context("Lưu và chạy Gateway ở bước Auth0 trước.")?;
                let issuer = auth0_issuer(&host.issuer)?;
                let audience = host.origin()?.join("mcp")?;
                let client_id = provider::valid_client_id(&read(self.client_id))?.to_owned();
                let callback = provider::chatgpt_callback(&read(self.callback))?;
                if self.confirm(w!("Xác nhận preset Auth0 60 ngày"), &format!(
                    "Cập nhật tenant {issuer}\r\nAPI {audience}\r\nClient ID {client_id}\r\nCallback {callback}\r\n\r\nAccess Token 86400 giây; Refresh Token tối đa và idle 5184000 giây; bật rotation, offline access và refresh_token. Hạn Access Token áp dụng cho toàn API này. Cần token Management API có read:resource_servers, update:resource_servers, read:clients, update:clients."
                )) {
                    self.status("Đang xác minh API và OAuth client rồi áp dụng preset…");
                    self.start(async move {
                        provider::apply_renewal_preset(issuer.as_str(), &audience, &client_id, &callback, token).await?;
                        Ok(Reply::Auth0RenewalApplied)
                    });
                }
            }
            AUTH0_CLIENT_CREATE | AUTH0_CLIENT_GRANT => {
                let host = load_host()?.context("Lưu và chạy Gateway từ bước Auth0 trước khi dùng API này.")?;
                let issuer = auth0_issuer(&host.issuer)?;
                let audience = host.origin()?.join("mcp")?;
                let token = read_sensitive(self.client_token);
                set(self.client_token, "");
                let mut state = ClientSetup {
                    issuer: issuer.to_string(),
                    audience: audience.to_string(),
                    callback: String::new(),
                    client_id: read(self.client_id).trim().to_owned(),
                };
                let callback = read(self.callback);
                if !callback.trim().is_empty() || id == AUTH0_CLIENT_CREATE {
                    state.callback = provider::chatgpt_callback(&callback)?.to_string();
                }
                if id == AUTH0_CLIENT_CREATE {
                    ensure!(state.client_id.is_empty(), "Đã có Client ID. Chọn Cấp bốn scope, hoặc xóa ID khỏi ô nếu muốn tạo ứng dụng khác.");
                    let callback = provider::chatgpt_callback(&state.callback)?;
                    if self.confirm(w!("Xác nhận tạo Auth0 OAuth client"), &format!(
                        "Tạo ứng dụng public PKCE trong {issuer} với callback này?\r\n\r\n{callback}"
                    )) {
                        self.status("Đang tạo OAuth client qua Auth0 Management API…");
                        self.start(async move {
                            state.client_id = provider::create_auth0_client(issuer.as_str(), &callback, token).await?;
                            save_client_setup(&state)?;
                            Ok(Reply::Auth0ClientCreated(state.client_id))
                        });
                    }
                } else {
                    state.client_id = provider::valid_client_id(&state.client_id)?.to_owned();
                    if self.confirm(w!("Xác nhận cấp OAuth scope"), &format!(
                        "Cấp devices:pair, files:read, files:write và dev:execute cho Client ID {} trên {audience}, tenant {issuer}?",
                        state.client_id
                    )) {
                        save_client_setup(&state)?;
                        self.status("Đang cấp scope User-Delegated Access qua Auth0 Management API…");
                        self.start(async move {
                            provider::grant_auth0_client(issuer.as_str(), &audience, &state.client_id, token).await?;
                            Ok(Reply::Auth0ClientGranted)
                        });
                    }
                }
            }
            GRANT_FULL => {
                if self.confirm(
                    w!("Xác nhận Full Access trên máy này"),
                    "Bật Full Access cho tài khoản OAuth đã xác nhận khi ghép máy này?\r\n\r\nChatGPT có thể đọc và thay đổi tệp, điều khiển desktop và ứng dụng, chạy PowerShell và dùng các provider đã bật. Quyền Windows, OAuth và vai trò chia sẻ vẫn được áp dụng.",
                ) {
                    configure_access(true)?;
                    self.describe_access();
                    self.status("Đã bật Full Access. Làm mới công cụ trong ChatGPT.");
                    self.refresh_until = Some(Instant::now() + Duration::from_secs(120));
                }
            }
            REVOKE => {
                if self.confirm(
                    w!("Tắt Full Access"),
                    "Tắt Full Access và trở về chế độ chỉ đọc hello.txt?",
                ) {
                    configure_access(false)?;
                    self.describe_access();
                    self.status("Đã tắt Full Access. Làm mới công cụ trong ChatGPT.");
                }
            }
            DRAFT => {
                save_draft(&self.draft())?;
                self.status("Đã lưu giá trị công khai cho lần mở sau.");
            }
            BROWSE => {
                if let Some(path) = crate::gui_pages::pick_executable(self.window)? {
                    set(self.ngrok, &validate_ngrok(&path)?.to_string_lossy());
                }
            }
            INSTALL => {
                self.status("WinGet đang kiểm tra/cài ngrok. Tối đa 120 giây.");
                self.start(async { Ok(Reply::Installed(install_ngrok().await?)) });
            }
            SAVE => {
                let draft = self.draft();
                let public = origin(&draft.public_origin)?;
                let issuer = auth0_issuer(&draft.issuer)?;
                let summary = format!(
                    "Khởi động Gateway qua {} với Auth0 {}? ngrok sẽ công bố endpoint HTTPS. Nếu đổi token hoặc EXE, tunnel của wizard sẽ khởi động lại.",
                    public, issuer
                );
                let summary = utf16(&summary);
                if unsafe {
                    MessageBoxW(
                        Some(self.window),
                        PCWSTR(summary.as_ptr()),
                        w!("Xác nhận self-host"),
                        MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
                    )
                } != IDYES
                {
                    return Ok(());
                }
                save_draft(&draft)?;
                let token = read_sensitive(self.secret);
                set(self.secret, "");
                self.public_ready = false;
                self.status("Đang kiểm tra Auth0 và khởi động supervisor...");
                self.start(async move {
                    let host = save_host(draft, token).await?;
                    start_host(&host)?;
                    Ok(Reply::Started(host))
                });
            }
            CHECK => {
                let host = load_host()?.context("Lưu và chạy cấu hình trước khi kiểm tra.")?;
                self.public_ready = false;
                self.refresh_until = Some(Instant::now() + Duration::from_secs(120));
                self.check_again = Instant::now();
                self.status("Đang kiểm tra lại TLS, OAuth, WebSocket và agent...");
                self.start(async move { Ok(Reply::Checked(device_status(&host).await?)) });
            }
            PAIR if self.public_ready && self.pending.is_none() => {
                ensure!(
                    shared_profile::Profile::load()?.is_none(),
                    "Máy đã ghép."
                );
                let endpoint = read(self.endpoint);
                let host = if self.pairing_only {
                    None
                } else {
                    Some(load_host()?.context("Chưa có cấu hình self-host.")?)
                };
                self.status("Đang tạo mã ghép máy…");
                self.start(async move {
                    let (endpoint, workspace) = if let Some(host) = host {
                        public_ready(&host).await?;
                        (host.public_origin, Some(sample_workspace()?))
                    } else {
                        (endpoint, None)
                    };
                    Ok(Reply::Pairing(Arc::new(
                        shared_profile::begin(&endpoint, workspace).await?,
                    )))
                });
            }
            COPY_PAIR => {
                if let Some(pending) = &self.pending {
                    arboard::Clipboard::new()?.set_text(pending.code.as_str())?;
                }
            }
            CONFIRM => {
                let Some(pending) = self.pending.clone() else {
                    return Ok(());
                };
                self.status("Đang xác nhận ghép máy với Gateway…");
                let confirmation = read_sensitive(self.confirm_code);
                set(self.confirm_code, "");
                self.start(async move {
                    pending.confirm(&confirmation).await?;
                    Ok(Reply::Confirmed)
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn tick(&mut self) {
        let now = Instant::now();
        if let Some(job) = &self.job {
            let result = match job.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => {
                    if self.pack_repairing
                        && let Some(progress) = crate::setup_pack::progress()
                    {
                        set(self.pack_report, &progress);
                    }
                    return;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err(anyhow::anyhow!("Setup task ended unexpectedly."))
                }
            };
            self.job = None;
            self.pack_repairing = false;
            match result {
                Ok(Reply::PackChecked(report)) => {
                    set(self.pack_report, &report.providers);
                    self.status(&report.summary);
                }
                Ok(Reply::PackInstalled) => {
                    set(
                        self.pack_report,
                        "Full Pack đã cài. Agent do wizard quản lý sẽ nạp lại cấu hình.",
                    );
                    self.status("Khi agent online, chọn Kiểm tra từng provider rồi làm mới tool list trong ChatGPT.");
                }
                Ok(Reply::Installed(path)) => {
                    if let Some(path) = path {
                        set(self.ngrok, &path.to_string_lossy());
                    }
                    self.status("Kiểm tra đường dẫn ngrok.exe. Nếu chưa hiện, dùng Chọn tệp.");
                }
                Ok(Reply::Started(host)) => {
                    self.hosted = true;
                    self.pin_host = host.pin_device.is_some();
                    self.paired |= self.pin_host;
                    self.show_origin(&host.public_origin);
                    set(self.issuer, &host.issuer);
                    if !self.pin_host && let Ok(state) = load_client_setup(Some(&host)) {
                        set(self.callback, &state.callback);
                        set(self.client_id, &state.client_id);
                    }
                    self.page = if self.pin_host {5} else {2};
                    self.show_page();
                    self.refresh_until = Some(now + Duration::from_secs(120));
                    self.status("Đã lưu cấu hình. Đang đợi Gateway và ngrok sẵn sàng.");
                }
                Ok(Reply::Checked(state)) => {
                    self.public_ready = state == SetupStatus::PublicReady;
                    self.paired = !self.public_ready;
                    self.status(match state {
                        SetupStatus::PinOnline => "OAuth/PIN, HTTPS và Windows Agent đã online. Sao chép URL để kết nối.",
                        SetupStatus::PublicReady => "TLS, OAuth challenge và WebSocket đã đạt. Tạo plugin trong ChatGPT, rồi lấy mã ghép.",
                        SetupStatus::Paired => "Đã ghép thật. Đang đợi Windows Agent online.",
                        SetupStatus::Online => "Agent online. Gọi fs_read với path hello.txt trong ChatGPT để hoàn tất.",
                        SetupStatus::Verified => "Windows Agent đã đọc đúng tệp mẫu qua Gateway. Có thể bật Full Access.",
                        SetupStatus::FullAccess => "Windows Agent online · Full Access đã bật.",
                    });
                    if matches!(
                        state,
                        SetupStatus::PinOnline | SetupStatus::Verified | SetupStatus::PublicReady | SetupStatus::FullAccess
                    ) {
                        self.refresh_until = None;
                    }
                }
                Ok(Reply::Pairing(pair)) => {
                    set(self.pairing_code, pair.code.as_str());
                    self.pending = Some(pair);
                    self.refresh_until = None;
                    self.status("Mã ghép có hạn 5 phút. Chạy device_pair rồi nhập mã xác nhận.");
                }
                Ok(Reply::Confirmed) => {
                    self.clear_pair();
                    self.paired = true;
                    self.public_ready = false;
                    if self.pairing_only {
                        crate::gui::notify_pairing_completed();
                        self.status("Đã ghép máy. Xem kết nối Windows Agent trên trang Tổng quan.");
                    } else {
                        self.page = 4;
                        self.show_page();
                        self.refresh_until = Some(now + Duration::from_secs(120));
                        self.status("Đã ghép thật. Đang đợi supervisor khởi động agent.");
                    }
                }
                Ok(Reply::NgrokDomain(domain)) => {
                    self.show_origin(domain.as_str());
                    self.status("Domain thuộc tài khoản ngrok. Dán agent authtoken và chọn Tìm URL và kiểm tra.");
                }
                Ok(Reply::TunnelVerified(draft)) => {
                    self.show_origin(&draft.public_origin);
                    set(self.ngrok, &draft.ngrok.to_string_lossy());
                    self.status("HTTPS đã tới đúng health endpoint trên máy này. Đã lưu URL và authtoken bằng DPAPI. Tiếp tục để chọn OAuth/PIN hoặc Auth0.");
                }
                Ok(Reply::Auth0ClientCreated(client_id)) => {
                    set(self.client_id, &client_id);
                    self.status("Đã tạo và lưu Client ID. Tiếp tục cấp bốn scope cho client qua API hoặc Auth0 Dashboard.");
                }
                Ok(Reply::CallbackSuggested(callback)) => {
                    set(self.callback, callback.as_str());
                    self.status("Issuer công bố RFC 9207. Đối chiếu callback với trang kết nối ChatGPT trước khi đăng ký client.");
                }
                Ok(Reply::Auth0ClientGranted) => {
                    self.status("Auth0 đã cấp bốn scope cho client. Bật Connection cần dùng và hoàn tất OAuth trong ChatGPT.");
                }
                Ok(Reply::Auth0RenewalApplied) => {
                    self.status("Đã xác nhận preset trong Auth0. Kết nối OAuth lại nếu cần token mới. Kiểm tra ChatGPT có xin offline_access và đổi refresh token.");
                }
                Ok(Reply::Auth0Created) => {
                    self.status("Đã tạo Auth0 API. Mở Application Access để cấp bốn scope cho OAuth client đã chọn.");
                }
                Ok(Reply::Auth0Checked { offline }) => {
                    let refresh = if offline {
                        "API đã bật Allow Offline Access."
                    } else {
                        "API chưa bật Allow Offline Access."
                    };
                    self.status(&format!("Identifier, RS256 và cả bốn scope đã đạt. {refresh} Đăng nhập ChatGPT để kiểm tra quyền thực tế."));
                }
                Err(error) => {
                    self.status(&error.to_string());
                }
            }
            self.check_again = now + Duration::from_secs(5);
            self.buttons();
        }
        if self.pending.as_ref().is_some_and(|pair| pair.expired()) {
            self.clear_pair();
            self.public_ready = self.pairing_only;
            self.status(if self.pairing_only {
                "Mã cũ đã hết hạn. Chọn Tạo mã ghép để lấy mã mới."
            } else {
                "Mã cũ đã hết hạn. Chọn Kiểm tra kết nối rồi tạo mã mới."
            });
            self.buttons();
        }
        if self.job.is_none()
            && self.refresh_until.is_some_and(|until| now < until)
            && (self.page >= 2 || self.public_ready)
            && now >= self.check_again
        {
            match load_host() {
                Ok(Some(host)) => {
                    self.start(async move { Ok(Reply::Checked(device_status(&host).await?)) })
                }
                Ok(None) => self.refresh_until = None,
                Err(error) => {
                    self.refresh_until = None;
                    self.status(&error.to_string());
                }
            }
        }
    }

    fn clear_pair(&mut self) {
        self.pending = None;
        set(self.pairing_code, "");
        set(self.confirm_code, "");
    }
}

fn set(window: HWND, text: &str) {
    let text = utf16(text);
    unsafe {
        let _ = SetWindowTextW(window, PCWSTR(text.as_ptr()));
    }
}

fn read_sensitive(window: HWND) -> Zeroizing<String> {
    let length = unsafe { GetWindowTextLengthW(window) }.max(0) as usize;
    let mut buffer = Zeroizing::new(vec![0; length + 1]);
    let read = unsafe { GetWindowTextW(window, &mut buffer) }.max(0) as usize;
    Zeroizing::new(String::from_utf16_lossy(&buffer[..read]))
}
