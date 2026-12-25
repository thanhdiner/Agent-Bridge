use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::mpsc,
};

use anyhow::{Context, Result, anyhow, ensure};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoTaskMemFree, CoUninitialize,
        },
        UI::{
            Controls::*, Input::KeyboardAndMouse::EnableWindow, Shell::*, WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, PWSTR, w},
};

use crate::{
    control_center::{self as backend, AndroidSettings, ConfigFile, ManagedProcess, Overview},
    files::WorkspaceConfig,
    gui::{
        BUTTON_STYLE, COMBO_STYLE, CONTENT_LEFT, OVERVIEW_TUNNEL_Y, OVERVIEW_VALUE_OFFSET,
        SIDEBAR_WIDTH, combo_height, control, ptr, read, scale, send, send_text, theme_list, utf16,
    },
};

pub const NAV: u16 = 200;
pub const ACTION: u16 = 220;
pub const ACTION_COUNT: u16 = 10;
pub const TABLE: u16 = 240;
pub const TABLE_SELECT: u16 = 241;
pub const DEVICE_SELECT: u16 = 242;
pub const TIMER: usize = 2;
const FIELD: u16 = 250;
pub const WORKSPACE_WRITABLE: u16 = FIELD + 5;
const SS_ENDELLIPSIS: u32 = 0x4000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Overview,
    Workspaces,
    Tools,
    Runtime,
    Android,
    Settings,
}

impl Page {
    pub const ALL: [Self; 6] = [
        Self::Overview,
        Self::Workspaces,
        Self::Tools,
        Self::Runtime,
        Self::Android,
        Self::Settings,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Overview => "Tổng quan",
            Self::Workspaces => "Ổ đĩa",
            Self::Tools => "Công cụ",
            Self::Runtime => "Tiến trình",
            Self::Android => "Android",
            Self::Settings => "Cấu hình",
        }
    }

    fn columns(self) -> &'static [(&'static str, i32)] {
        match self {
            Self::Overview | Self::Settings => &[],
            Self::Workspaces => &[
                ("Bí danh", 16),
                ("Thư mục", 43),
                ("Quyền", 18),
                ("Mô tả", 23),
            ],
            Self::Tools => &[],
            Self::Runtime => &[
                ("Thành phần", 28),
                ("PID", 14),
                ("Tiến trình", 42),
                ("Phiên Windows", 16),
            ],
            Self::Android => &[("Serial", 30), ("Trạng thái", 19), ("Thiết bị ADB", 51)],
        }
    }

    fn buttons(self) -> &'static [&'static str] {
        match self {
            Self::Overview => &[
                "Đặt mặc định",
                "Sao chép",
                "Mở",
                "Mở log",
                "Điều khiển .NET",
                "Ghép máy…",
                "Tài khoản ChatGPT",
            ],
            Self::Workspaces => &[
                "Tạo mới",
                "Chọn thư mục",
                "Lưu workspace",
                "Gỡ workspace",
                "Nhập từ .NET",
                "Tải lại",
            ],
            Self::Tools => &[],
            Self::Runtime => &[
                "Làm mới",
                "Chạy Rust Agent",
                "Dừng Rust",
                "Khởi động lại",
                "Mở log Rust",
                "Điều khiển .NET",
            ],
            Self::Android => &[
                "Quét ADB",
                "Ghép đôi",
                "Kết nối",
                "Ngắt kết nối",
                "Chạy Agent",
                "Dừng Agent",
            ],
            Self::Settings => &[
                "Lấy / Copy PIN",
                "Ẩn mã",
                "Từ chối",
                "Thu hồi phiên",
                "Làm mới PIN",
                "Lưu cấu hình",
                "Kiểm tra",
                "Mặc định",
                "Copy URL PIN",
                "Mở Plugins",
            ],
        }
    }
}

pub struct Pages {
    window: HWND,
    navigation: Vec<HWND>,
    info: HWND,
    drives_info: HWND,
    guide_box: HWND,
    status: HWND,
    table: HWND,
    device_label: HWND,
    device_select: HWND,
    account_label: HWND,
    account: HWND,
    buttons: Vec<HWND>,
    labels: Vec<HWND>,
    fields: Vec<HWND>,
    writable: HWND,
    pub page: Page,
    overview: Overview,
    config_path: PathBuf,
    config: Result<ConfigFile>,
    fixed_drives: Result<Vec<char>>,
    editing: Option<String>,
    runtime: Vec<Vec<String>>,
    android: Vec<Vec<String>>,
    android_fields: [String; 4],
    rust_worker: ManagedProcess,
    rust_worker_manually_managed: bool,
    setup_pack_revision: Option<String>,
    android_worker: ManagedProcess,
    pending: Option<(Page, mpsc::Receiver<Result<Completed>>)>,
    notice: String,
    pin_status: serde_json::Value,
    pin_revealed: Option<zeroize::Zeroizing<String>>,
    pin_online: bool,
    conn_saved_domain: String,
}

enum Completed {
    Overview(Overview),
    Android(Vec<Vec<String>>, String, PathBuf),
}

impl Pages {
    pub fn new(window: HWND, instance: HINSTANCE, config_path: PathBuf) -> Result<Self> {
        let child = |class, label, style, id| control(window, instance, class, label, style, id);
        let navigation = Page::ALL
            .iter()
            .enumerate()
            .map(|(index, page)| child(w!("BUTTON"), page.name(), BUTTON_STYLE, NAV + index as u16))
            .collect::<Result<_>>()?;
        let buttons = (0..ACTION_COUNT)
            .map(|index| child(w!("BUTTON"), "", BUTTON_STYLE, ACTION + index))
            .collect::<Result<_>>()?;
        let mut labels = Vec::with_capacity(5);
        let mut fields = Vec::with_capacity(5);
        for index in 0..5 {
            labels.push(child(w!("STATIC"), "", 0, 0)?);
            fields.push(child(
                w!("EDIT"),
                "",
                ES_AUTOHSCROLL as u32 | WS_BORDER.0,
                FIELD + index,
            )?);
        }
        let table = child(
            w!("SysListView32"),
            "",
            LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS | WS_BORDER.0,
            TABLE,
        )?;
        send(
            table,
            LVM_SETEXTENDEDLISTVIEWSTYLE,
            0,
            (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as isize,
        );
        theme_list(table);
        let android = AndroidSettings::load();
        Ok(Self {
            window,
            navigation,
            table,
            device_label: child(w!("STATIC"), "Thiết bị mặc định", 0, 0)?,
            device_select: child(w!("COMBOBOX"), "", COMBO_STYLE, DEVICE_SELECT)?,
            account_label: child(w!("STATIC"), "Tài khoản ghép", 0, 0)?,
            account: child(w!("STATIC"), "", SS_ENDELLIPSIS, 0)?,
            buttons,
            labels,
            fields,
            info: child(w!("STATIC"), "", SS_ENDELLIPSIS, 0)?,
            drives_info: child(w!("STATIC"), "", 0, 0)?,
            guide_box: child(
                w!("EDIT"),
                "",
                (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32 | WS_VSCROLL.0 | WS_BORDER.0,
                0,
            )?,
            status: child(w!("STATIC"), "", SS_ENDELLIPSIS, 0)?,
            writable: child(
                w!("BUTTON"),
                "Cho phép ghi",
                BS_AUTOCHECKBOX as u32,
                WORKSPACE_WRITABLE,
            )?,
            page: Page::Overview,
            overview: Overview::default(),
            config: ConfigFile::load(config_path.clone()),
            fixed_drives: backend::load_fixed_drives(&backend::drive_cache_path()),
            config_path,
            editing: None,
            runtime: Vec::new(),
            android: Vec::new(),
            android_fields: [
                android.adb_path,
                android.device_ip,
                android
                    .pairing_port
                    .map_or(String::new(), |p| p.to_string()),
                android
                    .connection_port
                    .map_or(String::new(), |p| p.to_string()),
            ],
            rust_worker: ManagedProcess::gateway_agent(),
            rust_worker_manually_managed: false,
            setup_pack_revision: None,
            android_worker: ManagedProcess::legacy_agent(),
            pending: None,
            notice: String::new(),
            pin_status: serde_json::json!({}),
            pin_revealed: None,
            pin_online: false,
            conn_saved_domain: String::new(),
        })
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn config(&self) -> Result<&ConfigFile> {
        self.config.as_ref().map_err(|error| anyhow!("{error}"))
    }

    pub fn set_external_provider(&mut self, name: &str, enabled: bool) -> Result<()> {
        self.config
            .as_mut()
            .map_err(|error| anyhow!("{error}"))?
            .set_external_provider(name, enabled)
    }

    pub fn overview(&self) -> &Overview {
        &self.overview
    }

    pub fn start_paired_worker(&mut self, endpoint: &str, desktop: bool) {
        if self.rust_worker_manually_managed {
            return;
        }
        let paired = crate::shared_profile::Profile::load()
            .ok()
            .flatten()
            .is_some_and(|profile| {
                crate::compat::validate_url(endpoint).is_ok_and(|base| profile.matches(&base))
            });
        if paired {
            let desktop = desktop || crate::setup::load_host().ok().flatten().is_some_and(|h|
                h.pin_device.is_some() && h.origin().ok() == crate::compat::validate_url(endpoint).ok());
            if let Err(error) = self
                .rust_worker
                .start_rust(endpoint, &self.config_path, desktop)
            {
                self.notice = error.to_string();
            }
        }
    }

    pub fn refresh_setup_worker(&mut self, endpoint: &str) {
        if self.rust_worker_manually_managed {
            return;
        }
        let revision = crate::setup_pack::revision();
        if revision != self.setup_pack_revision {
            if let Err(error) = self.rust_worker.stop() {
                self.notice = error.to_string();
                return;
            }
            self.setup_pack_revision = revision;
        }
        self.start_paired_worker(endpoint, false);
    }

    pub fn save_mcp_profile(
        &mut self,
        mode: crate::McpMode,
        endpoint: Option<&str>,
        desktop: Option<bool>,
    ) -> Result<()> {
        self.config
            .as_mut()
            .map_err(|error| anyhow!("{error}"))?
            .save_mcp_profile(mode, endpoint, desktop)
    }

    pub fn font(&self, font: usize, dpi: i32) {
        for handle in self
            .navigation
            .iter()
            .chain(&self.buttons)
            .chain(&self.labels)
            .chain(&self.fields)
            .chain([
                &self.table,
                &self.info,
                &self.account_label,
                &self.account,
                &self.drives_info,
                &self.guide_box,
                &self.status,
                &self.writable,
                &self.device_label,
                &self.device_select,
            ])
        {
            send(*handle, WM_SETFONT, font, 1);
        }
        combo_height(self.device_select, dpi);
    }

    pub fn show(&mut self, page: Page, endpoint: &str) {
        if self.page == Page::Android {
            for (index, cell) in self.android_fields.iter_mut().enumerate() {
                *cell = read(self.fields[index]);
            }
            set_text(self.fields[4], "");
        }
        self.page = page;
        self.notice.clear();
        self.setup_table();
        self.setup_fields();
        for (index, handle) in self.buttons.iter().enumerate() {
            if let Some(label) = page.buttons().get(index) {
                set_text(*handle, label);
            }
        }
        if page != Page::Settings {
            self.hide_pin();
        }
        if page == Page::Runtime {
            self.refresh_runtime();
        }
        if page == Page::Settings {
            self.load_connection_settings();
            if !cfg!(debug_assertions) || backend::rust_data().join("setup/pin-only").exists() {
                self.conn_saved_domain = endpoint.trim_end_matches('/').to_owned();
                set_text(self.fields[0], &self.conn_saved_domain);
                set_text(self.fields[1], "5230");
                let host = std::fs::read(backend::rust_data().join("shared-host.json"))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
                set_text(
                    self.fields[2],
                    host.as_ref()
                        .and_then(|v| v["oauthAuthority"].as_str())
                        .unwrap_or(""),
                );
                set_text(self.fields[3], "");
            }
            if let Ok(Some(host)) = crate::setup::load_host() {
                set_text(self.fields[2], &host.issuer);
            }
            self.refresh_pin(false);
        }
        if page == Page::Overview {
            self.fill_devices();
            self.refresh_overview(endpoint);
        }
        self.render();
    }

    pub fn layout(&self, width: i32, height: i32, dpi: i32) {
        let place = |control, x, y, w, h| {
            let dp = |value| scale(value, dpi);
            let _ = unsafe { MoveWindow(control, dp(x), dp(y), dp(w), dp(h), false) };
        };
        for (index, nav) in self.navigation.iter().enumerate() {
            place(*nav, 14, 83 + index as i32 * 40, SIDEBAR_WIDTH - 28, 34);
        }
        let visible = self.page != Page::Tools;
        let overview = self.page == Page::Overview;
        let workspaces = self.page == Page::Workspaces;
        let settings = self.page == Page::Settings;
        show(self.info, visible);
        show(self.drives_info, workspaces || settings);
        show(self.guide_box, settings);
        show(self.status, visible);
        show(self.table, visible && !overview && !settings);
        show(self.device_label, overview);
        show(self.device_select, overview);
        show(self.account_label, overview);
        show(self.account, overview);

        let labels = match self.page {
            Page::Workspaces => &["Bí danh", "Đường dẫn thư mục", "Mô tả"][..],
            Page::Android => &[
                "Đường dẫn adb.exe",
                "IP thiết bị",
                "Port ghép đôi",
                "Port kết nối",
                "Mã ghép đôi",
            ][..],
            Page::Settings => &[
                "Domain public HTTPS",
                "Port loopback",
                "OAuth Authority HTTPS",
                "PIN Device ID (che mặc định)",
            ][..],
            _ => &[],
        };
        for (index, handle) in self.labels.iter().enumerate() {
            let field = self.fields[index];
            show(*handle, index < labels.len());
            show(field, index < labels.len());
            if let Some(label) = labels.get(index) {
                set_text(*handle, label);
            }
        }
        show(self.writable, workspaces);
        for (index, handle) in self.buttons.iter().enumerate() {
            show(*handle, index < self.page.buttons().len());
        }
        if !visible {
            return;
        }

        let right = CONTENT_LEFT + width;
        if overview {
            let values = CONTENT_LEFT + OVERVIEW_VALUE_OFFSET;
            place(self.device_label, CONTENT_LEFT + 17, 213, 125, 22);
            place(self.device_select, values, 207, 260, 224);
            place(self.buttons[0], values + 270, 207, 118, 28);
            place(self.buttons[5], values + 398, 207, 108, 28);
            place(
                self.info,
                values,
                240,
                width - OVERVIEW_VALUE_OFFSET - 18,
                21,
            );
            place(self.account_label, CONTENT_LEFT + 17, 275, 125, 22);
            place(
                self.account,
                values,
                275,
                width - OVERVIEW_VALUE_OFFSET - 178,
                22,
            );
            place(self.buttons[6], right - 170, 269, 152, 28);
            place(self.buttons[1], right - 148, OVERVIEW_TUNNEL_Y, 80, 28);
            place(self.buttons[2], right - 60, OVERVIEW_TUNNEL_Y, 42, 28);
            place(self.status, CONTENT_LEFT, height - 81, width, 22);
            place(self.buttons[3], right - 250, height - 51, 94, 32);
            place(self.buttons[4], right - 146, height - 51, 146, 32);
            return;
        }

        if settings {
            place(self.info, CONTENT_LEFT, 70, width, 36);
            place(self.drives_info, CONTENT_LEFT, 108, width, 24);
            let field_box = |index: usize, x, y, w| {
                place(self.labels[index], x, y, w, 18);
                place(self.fields[index], x, y + 20, w, 25);
            };
            let half = (width - 14) / 2;
            field_box(0, CONTENT_LEFT, 138, width - 160);
            field_box(1, right - 146, 138, 146);
            field_box(2, CONTENT_LEFT, 190, half);
            field_box(3, CONTENT_LEFT + half + 14, 190, width - half - 14);
            let guide_top = 246;
            let guide_height = (height - 134 - guide_top).max(60);
            place(self.guide_box, CONTENT_LEFT, guide_top, width, guide_height);
            place(self.status, CONTENT_LEFT, height - 47, width, 24);
            let row1 = 5i32;
            let w1 = (width - (row1 - 1) * 7) / row1;
            for i in 0..row1 {
                place(
                    self.buttons[i as usize],
                    CONTENT_LEFT + i * (w1 + 7),
                    height - 124,
                    w1,
                    30,
                );
            }
            let row2 = 5i32;
            let w2 = (width - (row2 - 1) * 7) / row2;
            for i in 0..row2 {
                place(
                    self.buttons[(row1 + i) as usize],
                    CONTENT_LEFT + i * (w2 + 7),
                    height - 88,
                    w2,
                    30,
                );
            }
            return;
        }

        let form_height = if labels.is_empty() { 0 } else { 114 };
        let table_top = if workspaces { 142 } else { 110 };
        let form_top = height - 102 - form_height;
        place(self.info, CONTENT_LEFT, 72, width, 25);
        if workspaces {
            place(self.drives_info, CONTENT_LEFT, 99, width, 37);
        }
        place(
            self.table,
            CONTENT_LEFT,
            table_top,
            width,
            (form_top - table_top - 7).max(1),
        );
        place(self.status, CONTENT_LEFT, height - 47, width, 24);
        let col_space = width - 20;
        for (index, (_, percent)) in self.page.columns().iter().enumerate() {
            send(
                self.table,
                LVM_SETCOLUMNWIDTH,
                index,
                scale(col_space * percent / 100, dpi) as isize,
            );
        }
        let button_count = self.page.buttons().len() as i32;
        let button_width = (width - (button_count - 1) * 7) / button_count;
        for (index, handle) in self.buttons.iter().take(button_count as usize).enumerate() {
            place(
                *handle,
                CONTENT_LEFT + index as i32 * (button_width + 7),
                height - 88,
                button_width,
                31,
            );
        }

        let field_box = |index: usize, x, y, w| {
            place(self.labels[index], x, y, w, 20);
            place(self.fields[index], x, y + 22, w, 27);
        };
        if workspaces {
            field_box(0, CONTENT_LEFT, form_top, 155);
            field_box(1, CONTENT_LEFT + 169, form_top, width - 169);
            field_box(2, CONTENT_LEFT, form_top + 53, width - 158);
            place(self.writable, right - 140, form_top + 75, 140, 27);
        }
        if self.page == Page::Android {
            field_box(0, CONTENT_LEFT, form_top, width - 208);
            field_box(1, right - 194, form_top, 194);
            let field_width = (width - 24) / 3;
            for index in 0..3 {
                field_box(
                    index + 2,
                    CONTENT_LEFT + index as i32 * (field_width + 12),
                    form_top + 53,
                    field_width,
                );
            }
        }
    }

    pub fn action(&mut self, index: usize, endpoint: &str) {
        self.notice.clear();
        let result = match self.page {
            Page::Overview => self.overview_action(index, endpoint),
            Page::Workspaces => self.workspace_action(index),
            Page::Runtime => self.runtime_action(index, endpoint),
            Page::Android => self.android_action(index, endpoint),
            Page::Settings => self.settings_action(index),
            Page::Tools => Ok(()),
        };
        if let Err(error) = result {
            self.notice = error.to_string();
        }
        self.render();
    }

    pub fn refresh_overview(&mut self, endpoint: &str) {
        let endpoint = endpoint.to_owned();
        self.job(Page::Overview, "Đang kiểm tra Gateway…", async move {
            backend::overview(&endpoint).await.map(Completed::Overview)
        });
    }

    fn overview_action(&mut self, index: usize, endpoint: &str) -> Result<()> {
        match index {
            0 => {
                let selected = self
                    .selected_device()
                    .context("Chọn một thiết bị trong danh sách")?
                    .device_id
                    .clone();
                let endpoint = endpoint.to_owned();
                self.job(Page::Overview, "Đang lưu thiết bị mặc định…", async move {
                    backend::set_preferred(&endpoint, &selected)
                        .await
                        .map(Completed::Overview)
                });
            }
            1 | 2 => {
                let tunnel = self
                    .overview
                    .tunnel
                    .as_deref()
                    .context("Gateway chưa báo địa chỉ tunnel")?;
                if index == 1 {
                    arboard::Clipboard::new()?.set_text(tunnel)?;
                    self.notice = "Đã sao chép địa chỉ MCP của tunnel.".into();
                } else {
                    shell_open(tunnel)?;
                }
            }
            3 => open_logs(&self.overview.log_dir())?,
            4 => open_legacy()?,
            5 => crate::setup::launch_pairing(endpoint)?,
            6 => shell_open("https://chatgpt.com/settings/plugins-settings")?,
            _ => {}
        }
        Ok(())
    }

    fn setup_fields(&mut self) {
        match self.page {
            Page::Workspaces => self.edit_workspace(None),
            Page::Android => {
                for (index, value) in self.android_fields.iter().enumerate() {
                    set_text(self.fields[index], value);
                }
                send(self.fields[4], EM_SETPASSWORDCHAR, '●' as usize, 0);
                send(self.fields[4], EM_SETLIMITTEXT, 6, 0);
                set_text(self.fields[4], "");
            }
            _ => {}
        }
    }

    pub fn select_row(&mut self) {
        if self.page != Page::Workspaces {
            return;
        }
        if let Some(index) = self.selected() {
            self.edit_workspace(Some(index));
        }
    }

    fn edit_workspace(&mut self, index: Option<usize>) {
        let workspace = index.and_then(|index| self.config.as_ref().ok()?.workspaces.get(index));
        self.editing = workspace.map(|item| item.alias.clone());
        set_text(self.fields[0], workspace.map_or("", |item| &item.alias));
        set_text(
            self.fields[1],
            &workspace.map_or_else(String::new, |item| item.path.to_string_lossy().into_owned()),
        );
        set_text(
            self.fields[2],
            workspace
                .and_then(|item| item.description.as_deref())
                .unwrap_or(""),
        );
        send(
            self.writable,
            BM_SETCHECK,
            usize::from(workspace.is_some_and(|item| item.writable)),
            0,
        );
    }

    fn workspace_action(&mut self, index: usize) -> Result<()> {
        match index {
            0 => {
                send(
                    self.table,
                    LVM_SETITEMSTATE,
                    usize::MAX,
                    ptr(&LVITEMW {
                        stateMask: LVIS_SELECTED,
                        ..Default::default()
                    }),
                );
                self.edit_workspace(None);
                self.notice = "Nhập bí danh và thư mục để tạo workspace.".into();
            }
            1 => {
                if let Some(path) = pick_folder(self.window)? {
                    set_text(self.fields[1], &path.to_string_lossy());
                }
            }
            2..=4 => {
                let config = self.config.as_mut().map_err(|error| anyhow!("{error}"))?;
                let mut entries = config.workspaces.clone();
                match index {
                    2 => {
                        let alias = read(self.fields[0]).trim().to_owned();
                        let path = PathBuf::from(read(self.fields[1]).trim());
                        let description = read(self.fields[2]).trim().to_owned();
                        ensure!(
                            description.chars().count() <= 256
                                && !description.chars().any(char::is_control),
                            "Mô tả tối đa 256 ký tự và không chứa ký tự điều khiển"
                        );
                        if let Some(editing) = &self.editing {
                            entries.retain(|row| !row.alias.eq_ignore_ascii_case(editing));
                        }
                        entries.push(WorkspaceConfig {
                            alias,
                            path,
                            writable: send(self.writable, BM_GETCHECK, 0, 0) == 1,
                            description: (!description.is_empty()).then_some(description),
                        });
                    }
                    3 => {
                        let alias = self.editing.as_deref().context("Chọn workspace cần gỡ")?;
                        ensure!(
                            entries
                                .iter()
                                .any(|entry| entry.alias.eq_ignore_ascii_case(alias)),
                            "Workspace không còn trong cấu hình"
                        );
                        entries.retain(|entry| !entry.alias.eq_ignore_ascii_case(alias));
                    }
                    _ => {
                        let mut imported = 0;
                        for item in ConfigFile::original_workspaces()? {
                            if !entries
                                .iter()
                                .any(|entry| entry.alias.eq_ignore_ascii_case(&item.alias))
                            {
                                entries.push(item);
                                imported += 1;
                            }
                        }
                        if imported == 0 {
                            self.notice = "Các bí danh từ .NET đã có trong cấu hình Rust.".into();
                            return Ok(());
                        }
                    }
                }
                entries.sort_by_key(|entry| entry.alias.to_lowercase());
                config.save(entries)?;
                self.edit_workspace(None);
                self.notice = "Đã lưu cấu hình Rust. Mở lại MCP client để nạp workspace.".into();
            }
            5 => {
                self.config = ConfigFile::load(self.config_path.clone());
                self.edit_workspace(None);
                let drives = backend::refresh_fixed_drives(&backend::drive_cache_path())?;
                self.fixed_drives = Ok(drives);
                self.notice = self.config.as_ref().map_or_else(
                    |_| "Đã cập nhật ổ cứng. Không đọc được cấu hình workspace.".into(),
                    |_| "Đã cập nhật danh sách ổ cứng và tải lại workspace.".into(),
                );
            }
            _ => {}
        }
        Ok(())
    }

    fn runtime_action(&mut self, index: usize, endpoint: &str) -> Result<()> {
        if matches!(index, 1..=3) {
            self.rust_worker_manually_managed = true;
        }
        match index {
            1 | 3 => {
                if index == 3 {
                    self.rust_worker.stop()?;
                }
                let pid = self
                    .rust_worker
                    .start_rust(endpoint, &self.config_path, true)?;
                self.notice =
                    format!("Đã khởi động Windows Agent Rust, PID {pid}. Xem kết nối ở Tổng quan.");
            }
            2 => {
                self.rust_worker.stop()?;
                self.notice = "Đã dừng Windows Agent Rust do GUI khởi động.".into();
            }
            4 => open_logs(&backend::rust_data().join("logs"))?,
            5 => open_legacy()?,
            _ => {}
        }
        self.refresh_runtime();
        Ok(())
    }

    fn refresh_runtime(&mut self) {
        self.runtime = match backend::runtime_rows() {
            Ok(rows) => rows,
            Err(error) => {
                self.notice = error.to_string();
                Vec::new()
            }
        };
    }

    fn android_action(&mut self, index: usize, endpoint: &str) -> Result<()> {
        if index == 5 {
            self.android_worker.stop()?;
            self.notice = "Đã dừng Android Agent do GUI khởi động.".into();
            return Ok(());
        }
        let adb = backend::resolve_adb(&read(self.fields[0]))?;
        if index == 4 {
            let selected = self
                .selected()
                .and_then(|index| self.android.get(index))
                .filter(|row| row.get(1).is_some_and(|state| state == "device"))
                .context("Chọn một thiết bị ADB đã kết nối")?;
            let pid = self
                .android_worker
                .start_android(endpoint, &adb, &selected[0])?;
            self.notice = format!("Đã chạy Android Agent, PID {pid} · /mcp/android/a");
            return Ok(());
        }
        let address = read(self.fields[1]);
        let port = read(self.fields[if index == 1 { 2 } else { 3 }]);
        let action = match index {
            0 => None,
            1 => {
                let target = backend::adb_endpoint(&address, &port)?;
                let pin = read(self.fields[4]);
                ensure!(
                    pin.len() == 6 && pin.bytes().all(|unit| unit.is_ascii_digit()),
                    "Mã ghép đôi gồm đúng 6 số"
                );
                set_text(self.fields[4], "");
                Some(("pair", target, Some(pin)))
            }
            2 | 3 => Some((
                if index == 2 { "connect" } else { "disconnect" },
                backend::adb_endpoint(&address, &port)?,
                None,
            )),
            _ => return Ok(()),
        };
        self.job(Page::Android, "Đang chạy ADB…", async move {
            let detail = if let Some((command, target, pin)) = action {
                let result = backend::adb(
                    &adb,
                    &[command, &target],
                    pin.as_ref().map(|pin| format!("{pin}\n")),
                )
                .await?;
                let result = pin.map_or(result.clone(), |pin| result.replace(&pin, "••••••"));
                if command == "pair" {
                    let lower = result.to_ascii_lowercase();
                    ensure!(
                        lower.contains("successfully paired") || lower.contains("already paired"),
                        "ADB chưa xác nhận ghép đôi · {result}"
                    );
                } else if command == "connect" {
                    let lower = result.to_ascii_lowercase();
                    ensure!(
                        lower.contains("connected to"),
                        "ADB chưa xác nhận kết nối · {result}"
                    );
                }
                result
            } else {
                "Đã quét thiết bị ADB.".to_owned()
            };
            Ok(Completed::Android(
                backend::adb_devices(&adb).await?,
                detail,
                adb,
            ))
        });
        Ok(())
    }

    fn job(
        &mut self,
        page: Page,
        notice: &str,
        task: impl Future<Output = Result<Completed>> + Send + 'static,
    ) {
        if self.pending.is_some() {
            self.notice = "Đang chờ thao tác trước hoàn tất.".into();
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let result = std::thread::Builder::new()
            .name("agentbridge-control".into())
            .spawn(move || {
                let outcome = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(anyhow::Error::from)
                    .and_then(|runtime| runtime.block_on(task));
                let _ = sender.send(outcome);
            });
        match result {
            Ok(_) => {
                self.pending = Some((page, receiver));
                self.notice = notice.into();
                unsafe {
                    let _ = SetTimer(Some(self.window), TIMER, 100, None);
                }
            }
            Err(error) => self.notice = error.to_string(),
        }
        self.render();
    }

    pub fn poll(&mut self) -> bool {
        let Some((page, receiver)) = &self.pending else {
            return false;
        };
        let page = *page;
        let result = match receiver.try_recv() {
            Ok(value) => value,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow!("Tác vụ đã dừng")),
        };
        self.pending = None;
        let _ = unsafe { KillTimer(Some(self.window), TIMER) };
        self.notice.clear();
        match result {
            Ok(Completed::Overview(overview)) => self.overview = overview,
            Ok(Completed::Android(rows, notice, path)) => {
                self.android = rows;
                self.android_fields[0] = path.to_string_lossy().into_owned();
                if self.page == Page::Android {
                    set_text(self.fields[0], &self.android_fields[0]);
                }
                self.notice = notice;
            }
            Err(error) => {
                if page == Page::Overview {
                    self.overview = Overview::default();
                }
                self.notice = error.to_string();
            }
        }
        if self.page == Page::Overview {
            self.fill_devices();
        }
        self.render();
        true
    }

    fn setup_table(&self) {
        send(self.table, LVM_DELETEALLITEMS, 0, 0);
        while send(self.table, LVM_DELETECOLUMN, 0, 0) != 0 {}
        for (index, (title, _)) in self.page.columns().iter().enumerate() {
            let mut label = utf16(title);
            let column = LVCOLUMNW {
                mask: LVCF_TEXT | LVCF_WIDTH,
                pszText: PWSTR(label.as_mut_ptr()),
                cx: 100,
                ..Default::default()
            };
            send(self.table, LVM_INSERTCOLUMNW, index, ptr(&column));
        }
    }

    fn selected(&self) -> Option<usize> {
        usize::try_from(send(
            self.table,
            LVM_GETNEXTITEM,
            usize::MAX,
            LVNI_SELECTED as isize,
        ))
        .ok()
    }

    fn selected_device(&self) -> Option<&backend::Device> {
        let index = usize::try_from(send(self.device_select, CB_GETCURSEL, 0, 0)).ok()?;
        self.overview.devices.get(index)
    }

    fn fill_devices(&self) {
        send(self.device_select, CB_RESETCONTENT, 0, 0);
        for (index, device) in self.overview.devices.iter().enumerate() {
            send_text(self.device_select, CB_ADDSTRING, 0, &device.label);
            if self.overview.preferred.as_ref() == Some(&device.device_id) {
                send(self.device_select, CB_SETCURSEL, index, 0);
            }
        }
    }

    pub fn render_overview(&self) {
        let enabled = self.pending.is_none();
        let selected = self.selected_device();
        let detail = match selected {
            Some(device) => format!("Device ID   {}", device.device_id),
            None if self.overview.devices.is_empty() => "Chưa có thiết bị Windows".into(),
            None => "Chưa đặt thiết bị mặc định".into(),
        };
        set_text(self.info, &detail);
        let account = match &self.overview.paired_account {
            Some(account) => match &account.email {
                Some(email) => email.clone(),
                None => {
                    let issuer = url::Url::parse(&account.issuer).ok();
                    issuer.as_ref().and_then(url::Url::host_str).map_or_else(
                        || format!("ID {}", account.subject),
                        |host| format!("ID {}  ·  {}", account.subject, host),
                    )
                }
            },
            None if !self.overview.online => "Chưa kiểm tra được tài khoản".into(),
            None if self.overview.shared && self.overview.devices.is_empty() => "Chưa ghép".into(),
            None => "Gateway chưa cung cấp thông tin tài khoản ghép".into(),
        };
        set_text(self.account, &account);
        let status = if self.notice.is_empty() {
            &self.overview.activation
        } else {
            &self.notice
        };
        set_text(self.status, status);
        let can_set = selected
            .is_some_and(|device| self.overview.preferred.as_ref() != Some(&device.device_id));
        unsafe {
            let _ = EnableWindow(
                self.device_select,
                enabled && !self.overview.devices.is_empty(),
            );
            let _ = EnableWindow(self.buttons[0], enabled && !self.overview.shared && can_set);
            let _ = EnableWindow(self.buttons[1], enabled && self.overview.tunnel.is_some());
            let _ = EnableWindow(self.buttons[2], enabled && self.overview.tunnel.is_some());
        }
    }

    fn set_capture_protected(&self, protect: bool) {
        let affinity = if protect {
            WDA_EXCLUDEFROMCAPTURE
        } else {
            WDA_NONE
        };
        unsafe {
            let _ = SetWindowDisplayAffinity(self.window, affinity);
        }
    }

    fn hide_pin(&mut self) {
        if self.pin_revealed.is_some() {
            self.pin_revealed = None;
            self.set_capture_protected(false);
        }
    }

    pub fn poll_pin(&mut self) {
        if self.page == Page::Settings {
            self.refresh_pin(false);
            self.render_settings();
        }
    }

    fn refresh_pin(&mut self, fetch_pin: bool) {
        let cmd = if fetch_pin { "get_pin" } else { "status" };
        match crate::shared::pin_ipc(cmd) {
            Ok(mut val) => {
                self.pin_online = true;
                let changed = val.get("tag") != self.pin_status.get("tag");
                if changed {
                    self.hide_pin();
                }
                let pending = val
                    .get("pending")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                if !pending {
                    self.hide_pin();
                } else if fetch_pin && !changed {
                    if let Some(pin) = val.get("pin").and_then(serde_json::Value::as_str) {
                        self.set_capture_protected(true);
                        let copied = {
                            use arboard::SetExtWindows;
                            arboard::Clipboard::new()
                                .and_then(|mut c| {
                                    c.set()
                                        .exclude_from_monitoring()
                                        .exclude_from_cloud()
                                        .exclude_from_history()
                                        .text(pin)
                                })
                                .is_ok()
                        };
                        self.pin_revealed = Some(zeroize::Zeroizing::new(pin.to_owned()));
                        self.notice = if copied {
                            "Đã hiện & sao chép PIN (bật chống capture, không lưu lịch sử clipboard)."
                                .into()
                        } else {
                            "Đã hiện PIN (bật chống capture). Không sao chép được vào clipboard."
                                .into()
                        };
                    }
                }
                if let Some(obj) = val.as_object_mut() {
                    obj.remove("pin");
                }
                self.pin_status = val;
            }
            Err(_) => {
                self.pin_online = false;
                self.pin_status = serde_json::json!({});
                self.hide_pin();
            }
        }
    }

    fn conn_settings_path(&self) -> PathBuf {
        self.config_path
            .with_file_name("connection-settings-dev.json")
    }

    fn load_connection_settings(&mut self) {
        let path = self.conn_settings_path();
        let data = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
        let domain = data
            .as_ref()
            .and_then(|v| v.get("publicBaseUrl"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("https://your-domain.ngrok-free.dev");
        let port = data
            .as_ref()
            .and_then(|v| v.get("listenPort"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(5230);
        let authority = data
            .as_ref()
            .and_then(|v| v.get("oauthAuthority"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("https://your-tenant.us.auth0.com/");
        let pin_dev = data
            .as_ref()
            .and_then(|v| v.get("pinDeviceId"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        self.conn_saved_domain = domain.to_owned();
        set_text(self.fields[0], domain);
        set_text(self.fields[1], &port.to_string());
        set_text(self.fields[2], authority);
        send(self.fields[3], EM_SETPASSWORDCHAR, '●' as usize, 0);
        set_text(self.fields[3], pin_dev);
    }

    fn validate_connection_fields(&self) -> Result<(String, u16, String, String)> {
        let raw_domain = read(self.fields[0]);
        let domain = raw_domain.trim().trim_end_matches('/');
        let parsed = url::Url::parse(domain).context("Domain public phải là URL HTTPS hợp lệ")?;
        ensure!(parsed.scheme() == "https", "Domain public phải dùng HTTPS");
        ensure!(
            parsed.path() == "/" && parsed.query().is_none() && parsed.fragment().is_none(),
            "Domain public không được chứa path, query hoặc fragment"
        );
        let port: u16 = read(self.fields[1])
            .trim()
            .parse()
            .context("Port loopback phải là số từ 1024 đến 65535")?;
        ensure!(port >= 1024, "Port loopback phải >= 1024");
        let auth_raw = read(self.fields[2]).trim().to_owned();
        let auth_parsed =
            url::Url::parse(&auth_raw).context("OAuth Authority phải là URL HTTPS hợp lệ")?;
        ensure!(
            auth_parsed.scheme() == "https",
            "OAuth Authority phải dùng HTTPS"
        );
        let pin_dev = read(self.fields[3]).trim().to_owned();
        ensure!(
            pin_dev.is_empty()
                || (pin_dev.len() <= 80
                    && pin_dev
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')),
            "PIN Device ID chỉ gồm ký tự ASCII, '-' hoặc '_'"
        );
        Ok((
            parsed.origin().ascii_serialization(),
            port,
            auth_raw,
            pin_dev,
        ))
    }

    fn settings_action(&mut self, index: usize) -> Result<()> {
        ensure!(
            (cfg!(debug_assertions) && !backend::rust_data().join("setup/pin-only").exists()) || !matches!(index, 5 | 7),
            "Only available in Debug"
        );
        match index {
            0 => self.refresh_pin(true),
            1 => {
                self.hide_pin();
                self.notice = "Đã ẩn và xóa PIN khỏi giao diện.".into();
            }
            2 => {
                let val = crate::shared::pin_ipc("deny")?;
                self.pin_online = true;
                self.pin_status = val;
                self.hide_pin();
                self.notice = "Đã từ chối yêu cầu PIN đang chờ.".into();
            }
            3 => {
                let val = crate::shared::pin_ipc("revoke_all")?;
                self.pin_online = true;
                self.pin_status = val;
                self.hide_pin();
                self.notice = "Đã thu hồi toàn bộ phiên OAuth PIN.".into();
            }
            4 => self.refresh_pin(false),
            5 => {
                let (domain, port, authority, pin_dev) = self.validate_connection_fields()?;
                let domain_changed =
                    !self.conn_saved_domain.is_empty() && self.conn_saved_domain != domain;
                let path = self.conn_settings_path();
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let payload = serde_json::json!({
                    "publicBaseUrl": domain,
                    "listenPort": port,
                    "mcpEndpoint": format!("{domain}/mcp"),
                    "pinMcpEndpoint": format!("{domain}/pin/mcp"),
                    "oauthAuthority": authority,
                    "pinDeviceId": pin_dev,
                });
                std::fs::write(&path, serde_json::to_vec_pretty(&payload)?)?;
                set_text(self.fields[0], &domain);
                self.conn_saved_domain = domain;
                self.notice = if domain_changed {
                    "Đã lưu cấu hình dev riêng. Đổi domain cần xác thực lại OAuth và restart gateway dev."
                        .into()
                } else {
                    "Đã lưu cấu hình dev riêng (không chạm Shared production).".into()
                };
            }
            6 => {
                let (domain, port, _authority, _pin_dev) = self.validate_connection_fields()?;
                let (local_ok, remote_ok) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map(|rt| {
                        rt.block_on(async {
                            let local = reqwest::Client::builder()
                                .no_proxy()
                                .timeout(std::time::Duration::from_secs(3))
                                .build()
                                .ok();
                            let local_ok = match local {
                                Some(c) => c
                                    .get(format!("http://127.0.0.1:{port}/healthz"))
                                    .send()
                                    .await
                                    .is_ok_and(|r| r.status().is_success()),
                                None => false,
                            };
                            let remote = reqwest::Client::builder()
                                .timeout(std::time::Duration::from_secs(5))
                                .build()
                                .ok();
                            let remote_ok = match remote {
                                Some(c) => c
                                    .get(format!("{domain}/.well-known/oauth-authorization-server"))
                                    .header("ngrok-skip-browser-warning", "true")
                                    .send()
                                    .await
                                    .is_ok_and(|r| r.status().is_success()),
                                None => false,
                            };
                            (local_ok, remote_ok)
                        })
                    })
                    .unwrap_or((false, false));
                self.notice = format!(
                    "Kiểm tra: local 127.0.0.1:{port} {} · remote {domain} {}",
                    if local_ok { "OK" } else { "LỖI" },
                    if remote_ok { "OK" } else { "LỖI" }
                );
            }
            7 => {
                set_text(
                    self.fields[0],
                    "https://your-domain.ngrok-free.dev",
                );
                set_text(self.fields[1], "5230");
                set_text(self.fields[2], "https://your-tenant.us.auth0.com/");
                set_text(self.fields[3], "");
                self.notice =
                    "Đã khôi phục giá trị mặc định trên form (bấm 'Lưu cấu hình' để áp dụng)."
                        .into();
            }
            8 => {
                let (domain, _port, _authority, _pin_dev) = self.validate_connection_fields()?;
                let pin_url = format!("{domain}/pin/mcp");
                arboard::Clipboard::new()?.set_text(&pin_url)?;
                self.notice = format!("Đã sao chép MCP URL: {pin_url}");
            }
            9 => shell_open("https://chatgpt.com/settings/plugins-settings")?,
            _ => {}
        }
        Ok(())
    }

    fn render_settings(&self) {
        let pending = self
            .pin_status
            .get("pending")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let sessions = self
            .pin_status
            .get("sessions")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let tag = self
            .pin_status
            .get("tag")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("--------");
        let rem = self
            .pin_status
            .get("remainingSecs")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let synced_domain = read(self.fields[0]).trim().trim_end_matches('/').to_owned();
        let synced_port = read(self.fields[1]).trim().to_owned();
        let client = self
            .pin_status
            .get("client")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("OAuth");
        let info = if !self.pin_online {
            format!(
                "MCP: {synced_domain}/mcp  ·  PIN MCP: {synced_domain}/pin/mcp  ·  Local: 127.0.0.1:{synced_port}\nChưa kết nối được dịch vụ PIN."
            )
        } else if pending {
            format!(
                "MCP: {synced_domain}/mcp  ·  PIN MCP: {synced_domain}/pin/mcp\n{client} · Yêu cầu {tag} · còn {rem}s · {sessions} phiên hoạt động"
            )
        } else {
            format!(
                "MCP: {synced_domain}/mcp  ·  PIN MCP: {synced_domain}/pin/mcp\nĐang chờ yêu cầu OAuth PIN · {sessions} phiên hoạt động"
            )
        };
        let pin_line = match &self.pin_revealed {
            Some(pin) => format!(
                "Mã PIN: {}   (đang bật bảo vệ chống chụp màn hình)",
                pin.as_str()
            ),
            None if pending => "Mã PIN: ••••••••   (bấm 'Lấy / Copy PIN' để hiện)".into(),
            None => "Mã PIN: --------".into(),
        };
        let mode_label = if cfg!(debug_assertions) {
            "DEBUG (dữ liệu dev riêng — không ảnh hưởng Shared production)"
        } else {
            "PRODUCTION"
        };
        let plugin_name = if cfg!(debug_assertions) {
            "AgentBridge PIN Dev"
        } else {
            "AgentBridge"
        };
        let guide = format!(
            "HƯỚNG DẪN THIẾT LẬP PLUGIN CHATGPT  [{mode_label}]\r\n\
1. Mở ChatGPT (bấm 'Mở Plugins') → Plugins → Add custom MCP server.\r\n\
2. Điền đầy đủ các trường:\r\n\
   • Name: {plugin_name}\r\n\
   • Description: Kết nối desktop Windows qua OAuth PIN (tự refresh token, chỉ cấp quyền thiết bị đã ghép).\r\n\
   • MCP Server URL: {synced_domain}/pin/mcp   (bấm 'Copy URL PIN')\r\n\
   • Authentication: chọn OAuth (dùng DCR + PKCE S256, không cần Client ID/Secret thủ công).\r\n\
   • Advanced fields: để trống / mặc định (Discovery: {synced_domain}/.well-known/oauth-authorization-server · Scopes: dev:execute offline_access).\r\n\
3. Tích ô xác nhận tin cậy → bấm Create.\r\n\
4. Trên màn hình phê duyệt, bấm Continue → đối chiếu mã yêu cầu 8 ký tự với dòng trạng thái bên trên.\r\n\
5. Quay lại tab Cấu hình này → bấm 'Lấy / Copy PIN' → dán vào trình duyệt → bấm Cho phép (không gửi PIN vào chat; mã tự ẩn/xóa khi dùng hoặc hết hạn).\r\n\
6. Kiểm tra kết nối: bấm 'Kiểm tra' bên dưới (local /healthz & remote discovery) và gọi thử device_list trong ChatGPT."
        );
        let local_pin = backend::rust_data().join("setup/pin-only/host.json").is_file();
        let info = if local_pin { info.replace(&format!("MCP: {synced_domain}/mcp  ·  "), "") } else { info };
        set_text(self.info, &info);
        set_text(self.drives_info, &pin_line);
        let guide = if local_pin {
            format!("OAuth/PIN độc lập\r\nChatGPT, Gemini và Antigravity dùng {synced_domain}/pin/mcp (OAuth, PKCE S256).\r\nDuyệt redirect riêng trong Thiết lập self-host. Đối chiếu mã yêu cầu và tên ứng dụng trước khi lấy PIN. Chỉ nhập PIN tại đúng tên miền. PIN dùng một lần trong 120 giây. Thu hồi phiên để ngắt quyền.")
        } else if cfg!(debug_assertions) {
            guide
        } else {
            format!(
                "AgentBridge Shared · PRODUCTION\r\nChatGPT tiếp tục dùng {synced_domain}/mcp.\r\nAntigravity dùng {synced_domain}/pin/mcp qua OAuth và PKCE S256.\r\nĐối chiếu mã yêu cầu trên trình duyệt với mã ở trên trước khi bấm Lấy / Copy PIN. Chỉ nhập PIN vào trang phê duyệt của đúng máy chủ. PIN dùng một lần và hết hạn sau 120 giây."
            )
        };
        set_text(self.guide_box, &guide);
        let status = if self.notice.is_empty() {
            "Chỉ hiển thị mã khi bạn yêu cầu. Tự ẩn/xóa khi dùng/hết hạn. Không ghi log secret."
        } else {
            &self.notice
        };
        set_text(self.status, status);
        unsafe {
            let _ = EnableWindow(self.buttons[0], self.pin_online && pending);
            let _ = EnableWindow(self.buttons[1], self.pin_revealed.is_some());
            let _ = EnableWindow(self.buttons[2], self.pin_online && pending);
            let _ = EnableWindow(self.buttons[3], self.pin_online);
            let _ = EnableWindow(self.buttons[4], true);
            let _ = EnableWindow(self.buttons[5], cfg!(debug_assertions) && !local_pin);
            let _ = EnableWindow(self.buttons[6], true);
            let _ = EnableWindow(self.buttons[7], cfg!(debug_assertions) && !local_pin);
            let _ = EnableWindow(self.buttons[8], true);
            let _ = EnableWindow(self.buttons[9], true);
        }
    }

    fn render(&mut self) {
        match self.page {
            Page::Overview => return self.render_overview(),
            Page::Settings => return self.render_settings(),
            Page::Tools => return,
            _ => {}
        }
        let selected = self.selected();
        let (rows, text): (Vec<Vec<String>>, String) = match self.page {
            Page::Workspaces => {
                let drives = match &self.fixed_drives {
                    Ok(drives) if !drives.is_empty() => {
                        let letters: Vec<_> =
                            drives.iter().map(|letter| format!("{letter}:")).collect();
                        format!("Ổ cứng đã lưu   ·   {}", letters.join("   "))
                    }
                    Ok(_) => "Ổ cứng đã lưu   ·   Không có ổ cứng gắn ký tự".into(),
                    Err(_) => "Chưa đọc được danh sách ổ cứng. Bấm Tải lại để dò lại.".into(),
                };
                set_text(self.drives_info, &drives);
                let list = self
                    .config
                    .as_ref()
                    .map(|config| {
                        config
                            .workspaces
                            .iter()
                            .map(|entry| {
                                vec![
                                    entry.alias.clone(),
                                    entry.path.to_string_lossy().into_owned(),
                                    if entry.writable {
                                        "Đọc và ghi"
                                    } else {
                                        "Chỉ đọc"
                                    }
                                    .into(),
                                    entry.description.clone().unwrap_or_default(),
                                ]
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (
                    list,
                    format!("Bí danh tùy chọn   ·   {}", self.config_path.display()),
                )
            }
            Page::Runtime => {
                let detail = self
                    .rust_worker
                    .pid()
                    .map_or_else(|| "đã dừng".into(), |pid| format!("PID {pid}"));
                (
                    self.runtime.clone(),
                    format!("Rust Windows Agent do GUI quản lý   ·   {detail}"),
                )
            }
            Page::Android => {
                let detail = self
                    .android_worker
                    .pid()
                    .map_or_else(|| "đã dừng".into(), |pid| format!("PID {pid}"));
                (
                    self.android.clone(),
                    format!(
                        "Android Agent do GUI quản lý   ·   {detail}   |   Kết nối Android MCP"
                    ),
                )
            }
            Page::Overview | Page::Settings | Page::Tools => unreachable!(),
        };
        set_text(self.info, &text);
        let status = if !self.notice.is_empty() {
            self.notice.as_str()
        } else {
            match self.page {
                Page::Workspaces => self.config.as_ref().err().map_or(
                    "Workspace áp dụng cho MCP stdio và Windows Agent Rust.",
                    |_| "Cấu hình workspace chưa đọc được. Dùng Tải lại sau khi sửa tệp.",
                ),
                Page::Runtime => "Dừng và khởi động lại áp dụng cho tiến trình do cửa sổ này mở.",
                Page::Android => {
                    "Nhập thông tin từ Wireless debugging trên thiết bị rồi chọn thao tác ADB."
                }
                Page::Overview | Page::Settings | Page::Tools => unreachable!(),
            }
        };
        set_text(self.status, status);
        let enabled = self.pending.is_none();
        for button in &self.buttons {
            let _ = unsafe { EnableWindow(*button, enabled) };
        }
        send(self.table, WM_SETREDRAW, 0, 0);
        send(self.table, LVM_DELETEALLITEMS, 0, 0);
        for (index, row) in rows.iter().enumerate() {
            if row.is_empty() {
                continue;
            }
            let mut name = utf16(&row[0]);
            let item = LVITEMW {
                mask: LVIF_TEXT,
                iItem: index as i32,
                pszText: PWSTR(name.as_mut_ptr()),
                ..Default::default()
            };
            let index = send(self.table, LVM_INSERTITEMW, 0, ptr(&item));
            if index < 0 {
                continue;
            }
            for (field, value) in row.iter().enumerate().skip(1) {
                let mut text = utf16(value);
                let item = LVITEMW {
                    iSubItem: field as i32,
                    pszText: PWSTR(text.as_mut_ptr()),
                    ..Default::default()
                };
                send(self.table, LVM_SETITEMTEXTW, index as usize, ptr(&item));
            }
        }
        if let Some(index) = selected.filter(|index| *index < rows.len()) {
            send(
                self.table,
                LVM_SETITEMSTATE,
                index,
                ptr(&LVITEMW {
                    state: LVIS_SELECTED,
                    stateMask: LVIS_SELECTED,
                    ..Default::default()
                }),
            );
        }
        send(self.table, WM_SETREDRAW, 1, 0);
    }
}

fn show(window: HWND, visible: bool) {
    let _ = unsafe { ShowWindow(window, if visible { SW_SHOWNA } else { SW_HIDE }) };
}

fn set_text(window: HWND, value: &str) {
    let text = utf16(value);
    let _ = unsafe { SetWindowTextW(window, PCWSTR(text.as_ptr())) };
}

fn open_logs(path: &Path) -> Result<()> {
    ensure!(path.is_dir(), "Chưa có thư mục log");
    shell_open(&path.to_string_lossy())
}

fn open_legacy() -> Result<()> {
    shell_open(&backend::legacy_binary("desktop")?.to_string_lossy())
}

pub(crate) fn shell_open(target: &str) -> Result<()> {
    let target = utf16(target);
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(target.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    ensure!(result.0 as isize > 32, "Windows không mở được mục đã chọn");
    Ok(())
}

fn pick_folder(window: HWND) -> Result<Option<PathBuf>> {
    pick_path(window, true)
}

pub(crate) fn pick_executable(window: HWND) -> Result<Option<PathBuf>> {
    pick_path(window, false)
}

fn pick_path(window: HWND, folder: bool) -> Result<Option<PathBuf>> {
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _apartment = Apartment;
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let mode = if folder {
            FOS_PICKFOLDERS
        } else {
            windows::Win32::UI::Shell::FOS_FILEMUSTEXIST
        };
        dialog.SetOptions(dialog.GetOptions()? | mode | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)?;
        dialog.SetTitle(if folder {
            w!("Chọn thư mục workspace")
        } else {
            w!("Chọn ngrok.exe")
        })?;
        if let Err(error) = dialog.Show(Some(window)) {
            if error.code().0 as u32 == 0x8007_04c7 {
                return Ok(None);
            }
            return Err(error.into());
        }
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let value = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        Ok(Some(PathBuf::from(value?)))
    }
}
