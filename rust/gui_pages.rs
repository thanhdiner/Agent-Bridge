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
}

impl Page {
    pub const ALL: [Self; 5] = [
        Self::Overview,
        Self::Workspaces,
        Self::Tools,
        Self::Runtime,
        Self::Android,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Overview => "Tổng quan",
            Self::Workspaces => "Ổ đĩa",
            Self::Tools => "Công cụ",
            Self::Runtime => "Tiến trình",
            Self::Android => "Android",
        }
    }

    fn columns(self) -> &'static [(&'static str, i32)] {
        match self {
            Self::Overview => &[],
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
        }
    }
}

pub struct Pages {
    window: HWND,
    navigation: Vec<HWND>,
    info: HWND,
    drives_info: HWND,
    status: HWND,
    table: HWND,
    device_label: HWND,
    device_select: HWND,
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
        let buttons = (0..6)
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
            buttons,
            labels,
            fields,
            info: child(w!("STATIC"), "", SS_ENDELLIPSIS, 0)?,
            drives_info: child(w!("STATIC"), "", 0, 0)?,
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
                &self.drives_info,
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
        if page == Page::Runtime {
            self.refresh_runtime();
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
        show(self.info, visible);
        show(self.drives_info, workspaces);
        show(self.status, visible);
        show(self.table, visible && !overview);
        show(self.device_label, overview);
        show(self.device_select, overview);

        let labels = match self.page {
            Page::Workspaces => &["Bí danh", "Đường dẫn thư mục", "Mô tả"][..],
            Page::Android => &[
                "Đường dẫn adb.exe",
                "IP thiết bị",
                "Port ghép đôi",
                "Port kết nối",
                "Mã ghép đôi",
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
            place(
                self.info,
                values,
                240,
                width - OVERVIEW_VALUE_OFFSET - 18,
                21,
            );
            place(self.buttons[1], right - 148, OVERVIEW_TUNNEL_Y, 80, 28);
            place(self.buttons[2], right - 60, OVERVIEW_TUNNEL_Y, 42, 28);
            place(self.status, CONTENT_LEFT, height - 81, width, 22);
            place(self.buttons[3], right - 250, height - 51, 94, 32);
            place(self.buttons[4], right - 146, height - 51, 146, 32);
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
        let _ = unsafe { EnableWindow(self.buttons[0], enabled && !self.overview.shared) };
        set_text(self.info, &detail);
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
            let _ = EnableWindow(self.buttons[0], enabled && can_set);
            let _ = EnableWindow(self.buttons[1], enabled && self.overview.tunnel.is_some());
            let _ = EnableWindow(self.buttons[2], enabled && self.overview.tunnel.is_some());
        }
    }

    fn render(&mut self) {
        match self.page {
            Page::Overview => return self.render_overview(),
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
            Page::Overview | Page::Tools => unreachable!(),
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
                Page::Overview | Page::Tools => unreachable!(),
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
