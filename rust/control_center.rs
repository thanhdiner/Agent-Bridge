use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fs,
    io::{PipeWriter, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use process_wrap::tokio::{ChildWrapper, CommandWrap, CreationFlags, JobObject, KillOnDrop};
use serde::Deserialize;
use serde_json::Value;
use windows::{
    Win32::{
        Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives, GetVolumeNameForVolumeMountPointW},
        System::{Threading::CREATE_NO_WINDOW, WindowsProgramming::DRIVE_FIXED},
    },
    core::PCWSTR,
};

use crate::{
    compat, external,
    files::{WorkspaceConfig, Workspaces},
    lifecycle::{BoundedLog, RestartPolicy},
    shared_profile::{PairedAccount, Profile},
};

pub const DEFAULT_GATEWAY: &str = "http://127.0.0.1:5227";
const HIDDEN: u32 = 0x0800_0000;

#[derive(Default)]
pub struct Overview {
    pub online: bool,
    pub shared: bool,
    pub devices: Vec<Device>,
    pub online_devices: usize,
    pub paired_account: Option<PairedAccount>,
    pub preferred: Option<String>,
    pub tunnel: Option<String>,
    pub activation: String,
}

impl Overview {
    pub fn log_dir(&self) -> PathBuf {
        let legacy = legacy_data().join("logs");
        if !self.shared && legacy.is_dir() {
            return legacy;
        }
        rust_data().join("logs")
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub device_id: String,
    pub label: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Devices {
    devices: Vec<Device>,
    preferred_device_id: Option<String>,
}

pub async fn overview(endpoint: &str) -> Result<Overview> {
    let base = compat::validate_url(endpoint)?;
    let client = compat::http_client(&base)?;
    let health = get_json::<Value>(&client, base.join("healthz")?);
    let devices = get_json::<Devices>(&client, base.join("api/devices")?);
    let metadata = get_json::<Value>(
        &client,
        base.join(".well-known/oauth-protected-resource/mcp")?,
    );
    let (health, devices, metadata) = tokio::join!(health, devices, metadata);
    let health = health.context("Gateway chưa phản hồi /healthz")?;
    ensure!(
        health["status"] == "ok" && health["service"] == "AgentBridge.Gateway",
        "Endpoint chưa trả về trạng thái AgentBridge"
    );
    if devices.is_err()
        && metadata
            .as_ref()
            .ok()
            .and_then(|data| data["resource"].as_str())
            .and_then(|resource| url::Url::parse(resource).ok())
            .is_some_and(|url| url.path() == "/mcp")
    {
        let profile = Profile::load()?.filter(|profile| profile.matches(&base));
        let (activation, online_devices, paired_account) = match &profile {
            Some(profile) => match profile.status(&client, &base).await {
                Ok(status) => (
                    if status.online {
                        "Windows Agent đã kết nối Shared"
                    } else {
                        "Máy đã ghép. Hãy chạy Windows Agent Rust."
                    },
                    usize::from(status.online),
                    status.account,
                ),
                Err(_) => ("Gateway không xác nhận được liên kết của máy này.", 0, None),
            },
            None => ("Máy chưa ghép. Chọn Ghép máy để tạo mã.", 0, None),
        };
        let devices = profile.as_ref().map(|profile| Device {
            device_id: profile.device_id.clone(),
            label: env::var("COMPUTERNAME").unwrap_or_else(|_| "Máy này".into()),
        });
        return Ok(Overview {
            online: true,
            shared: true,
            devices: devices.into_iter().collect(),
            online_devices,
            paired_account,
            preferred: profile.as_ref().map(|profile| profile.device_id.clone()),
            tunnel: Some(base.join("mcp")?.to_string()),
            activation: activation.into(),
        });
    }
    let devices = devices.context("Không đọc được thiết bị Windows")?;
    let tunnel = metadata
        .ok()
        .and_then(|data| {
            data["resource"]
                .as_str()
                .and_then(|s| url::Url::parse(s).ok())
        })
        .filter(|url| url.scheme() == "https" && !is_loopback(url))
        .map(|url| url.to_string());
    let device = devices.preferred_device_id.as_deref().or_else(|| {
        devices
            .devices
            .first()
            .map(|entry| entry.device_id.as_str())
    });
    let mut activation = "Chưa có thiết bị".to_owned();
    if let Some(device) = device {
        let url = with_path(&base, "api/device-activation/status/", device)?;
        activation = match get_json::<Value>(&client, url).await {
            Ok(data) if data["activated"] == true => "Đã kích hoạt".into(),
            Ok(_) => "Chưa kích hoạt".into(),
            Err(_) => "Chưa đọc được trạng thái".into(),
        };
    }
    Ok(Overview {
        online: true,
        shared: false,
        online_devices: devices.devices.len(),
        paired_account: None,
        devices: devices.devices,
        preferred: devices.preferred_device_id,
        tunnel,
        activation,
    })
}

pub async fn set_preferred(endpoint: &str, device_id: &str) -> Result<Overview> {
    let (url, client) = local_api(endpoint)?;
    client
        .put(with_path(&url, "api/devices/preferred/", device_id)?)
        .timeout(Duration::from_secs(5))
        .send()
        .await?
        .error_for_status()?;
    overview(endpoint).await
}

fn with_path(base: &url::Url, prefix: &str, component: &str) -> Result<url::Url> {
    let mut target = base.join(prefix)?;
    target
        .path_segments_mut()
        .map_err(|_| anyhow::anyhow!("URL không hợp lệ"))?
        .pop_if_empty()
        .push(component);
    Ok(target)
}

pub async fn get_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: url::Url,
) -> Result<T> {
    Ok(client
        .get(url)
        .timeout(Duration::from_secs(5))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

pub fn local_api(endpoint: &str) -> Result<(url::Url, reqwest::Client)> {
    let base = compat::validate_url(endpoint)?;
    ensure!(is_loopback(&base), "Chỉ lưu cài đặt Gateway trên máy này");
    let http = compat::http_client(&base)?;
    Ok((base, http))
}

pub fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain("localhost")) => true,
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        _ => false,
    }
}

fn data_path(name: &str) -> PathBuf {
    env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join(name)
}

pub fn legacy_data() -> PathBuf {
    data_path("AgentBridge")
}
pub fn rust_data() -> PathBuf {
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("AGENTBRIDGE_DEV_DATA_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    data_path("AgentBridge-Rust")
}

pub fn default_config_path() -> PathBuf {
    rust_data().join("config.json")
}

pub fn drive_cache_path() -> PathBuf {
    rust_data().join("fixed-drives.json")
}

pub fn load_fixed_drives(path: &Path) -> Result<Vec<char>> {
    if let Some(drives) = read_fixed_drives(path)? {
        return Ok(drives);
    }
    match scan_and_save_fixed_drives(path, None) {
        Ok(drives) => Ok(drives),
        Err(error) => read_fixed_drives(path)?.ok_or(error),
    }
}

fn read_fixed_drives(path: &Path) -> Result<Option<Vec<char>>> {
    optional_file(path)?
        .map(|data| {
            let drives: Vec<char> =
                serde_json::from_slice(&data).context("Danh sách ổ cứng đã lưu không hợp lệ")?;
            ensure!(
                drives.iter().all(char::is_ascii_uppercase)
                    && drives.windows(2).all(|pair| pair[0] < pair[1]),
                "Danh sách ổ cứng đã lưu không hợp lệ"
            );
            Ok(drives)
        })
        .transpose()
}

pub fn refresh_fixed_drives(path: &Path) -> Result<Vec<char>> {
    let previous = optional_file(path)?;
    scan_and_save_fixed_drives(path, previous.as_deref())
}

fn scan_and_save_fixed_drives(path: &Path, previous: Option<&[u8]>) -> Result<Vec<char>> {
    let mask = unsafe { GetLogicalDrives() };
    if mask == 0 {
        return Err(std::io::Error::last_os_error()).context("Không dò được ổ đĩa Windows");
    }
    let mut drives = Vec::new();
    for letter in b'A'..=b'Z' {
        if mask & (1 << (letter - b'A')) == 0 {
            continue;
        }
        if is_fixed_volume(letter) {
            drives.push(char::from(letter));
        }
    }
    atomic_save(path, &serde_json::to_vec(&drives)?, previous)
        .context("Không lưu được danh sách ổ cứng")?;
    Ok(drives)
}

pub(crate) fn is_fixed_volume(letter: u8) -> bool {
    let root = [u16::from(letter), b':' as u16, b'\\' as u16, 0];
    let root = PCWSTR(root.as_ptr());
    let mut volume = [0; 50];
    // A substituted drive can report DRIVE_FIXED without being a volume mount point.
    unsafe {
        GetDriveTypeW(root) == DRIVE_FIXED
            && GetVolumeNameForVolumeMountPointW(root, &mut volume).is_ok()
    }
}

pub struct ConfigFile {
    pub path: PathBuf,
    pub workspaces: Vec<WorkspaceConfig>,
    pub external_mcp: external::Config,
    original: Option<Vec<u8>>,
}

impl ConfigFile {
    pub fn load(path: PathBuf) -> Result<Self> {
        let original = optional_file(&path)?;
        let root = parse_config(original.as_deref())?;
        let workspaces = if let Some(value) = root.get("workspaces") {
            serde_json::from_value(value.clone()).context("Cấu hình workspace không hợp lệ")?
        } else {
            Vec::new()
        };
        let external_mcp = root
            .get("externalMcp")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .context("Cấu hình MCP external không hợp lệ")?
            .unwrap_or_default();
        Ok(Self {
            path,
            workspaces,
            external_mcp,
            original,
        })
    }

    pub fn save(&mut self, workspaces: Vec<WorkspaceConfig>) -> Result<()> {
        Workspaces::new(workspaces.clone())?;
        let mut root = parse_config(self.original.as_deref())?;
        root["workspaces"] = serde_json::to_value(&workspaces)?;
        self.save_root(&root)?;
        self.workspaces = workspaces;
        Ok(())
    }

    pub fn save_mcp_profile(
        &mut self,
        mode: crate::McpMode,
        endpoint: Option<&str>,
        desktop: Option<bool>,
    ) -> Result<()> {
        let mut root = parse_config(self.original.as_deref())?;
        if let Some(value) = endpoint {
            compat::validate_url(value)?;
            let gateway = root
                .as_object_mut()
                .expect("config object")
                .entry("gateway")
                .or_insert_with(|| serde_json::json!({}));
            gateway
                .as_object_mut()
                .context("Cấu hình Gateway không hợp lệ")?
                .insert("url".into(), serde_json::json!(value));
        }
        if let Some(value) = desktop {
            root["desktop"] = serde_json::json!(value);
        }
        root["mcpMode"] = serde_json::to_value(mode)?;
        self.save_root(&root)
    }

    pub fn set_external_provider(&mut self, name: &str, enabled: bool) -> Result<()> {
        let mut updated = self.external_mcp.clone();
        ensure!(
            updated.names().contains(name),
            "Provider không có trong cấu hình"
        );
        if enabled {
            updated.enabled.insert(name.into());
        } else {
            updated.enabled.remove(name);
        }
        let mut root = parse_config(self.original.as_deref())?;
        root["externalMcp"] = serde_json::to_value(&updated)?;
        self.save_root(&root)?;
        self.external_mcp = updated;
        Ok(())
    }

    fn save_root(&mut self, root: &Value) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(root)?;
        atomic_save(&self.path, &bytes, self.original.as_deref())?;
        self.original = Some(bytes);
        Ok(())
    }

    pub fn original_workspaces() -> Result<Vec<WorkspaceConfig>> {
        let bytes = match optional_file(&legacy_data().join("config.json"))? {
            Some(bytes) => bytes,
            None => optional_file(&rust_data().join("legacy-workspaces.json"))?
                .context("Không tìm thấy cấu hình workspace của bản gốc")?,
        };
        let config: Value = serde_json::from_slice(&bytes)?;
        let aliases = config["Workspaces"]["Aliases"]
            .as_object()
            .context("Bản gốc chưa có workspace đã cấu hình")?;
        let mut result = Vec::new();
        for (alias, entry) in aliases {
            if let Some(path) = entry["Path"].as_str() {
                result.push(WorkspaceConfig {
                    alias: alias.clone(),
                    path: PathBuf::from(path),
                    writable: entry["Writable"].as_bool().unwrap_or(false),
                    description: entry["Description"].as_str().map(str::to_owned),
                });
            }
        }
        Ok(result)
    }
}

fn parse_config(data: Option<&[u8]>) -> Result<Value> {
    let root = data
        .map(serde_json::from_slice)
        .transpose()?
        .unwrap_or_else(|| serde_json::json!({}));
    ensure!(root.is_object(), "Tệp cấu hình phải là một JSON object");
    Ok(root)
}

pub(crate) fn optional_file(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Đọc {}", path.display())),
    }
}

pub(crate) fn atomic_save(path: &Path, data: &[u8], expected: Option<&[u8]>) -> Result<()> {
    let dir = path.parent().context("Cấu hình không có thư mục cha")?;
    fs::create_dir_all(dir)?;
    let mut staged = tempfile::NamedTempFile::new_in(dir)?;
    staged.write_all(data)?;
    staged.as_file().sync_all()?;
    ensure!(
        optional_file(path)?.as_deref() == expected,
        "Cấu hình đã thay đổi. Hãy tải lại trước khi lưu."
    );
    if expected.is_none() {
        staged.persist_noclobber(path)?;
    } else {
        staged.persist(path)?;
    }
    Ok(())
}

pub fn legacy_binary(component: &str) -> Result<PathBuf> {
    let (relative_path, file_name) = match component {
        "desktop" => (
            "src/AgentBridge.Desktop/bin/Release/net8.0-windows",
            "AgentBridge.Desktop.exe",
        ),
        "android" => (
            "src/LocalMcp.Agent.AndroidAdb/bin/Release/net8.0",
            "LocalMcp.Agent.AndroidAdb.exe",
        ),
        _ => bail!("Thành phần AgentBridge không hợp lệ"),
    };
    let installed = legacy_data().join("App");
    let published = match component {
        "android" => installed.join("services/android-agent").join(file_name),
        _ => installed.join(file_name),
    };
    let exe = env::current_exe()?;
    let builds = exe
        .ancestors()
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name == "AgentBridge-Rust")
        })
        .and_then(Path::parent)
        .map(|parent| parent.join("AgentBridge"));
    let mut options = Vec::new();
    if let Some(path) = builds {
        options.push(path.join(relative_path).join(file_name));
        let publish = path.join("artifacts/publish/AgentBridge");
        options.push(if component == "android" {
            publish.join("services/android-agent").join(file_name)
        } else {
            publish.join(file_name)
        });
    }
    options.push(published);
    options
        .into_iter()
        .find(|path| path.is_file())
        .with_context(|| format!("Không tìm thấy {file_name} của AgentBridge"))
}

pub struct ManagedProcess {
    running: Option<RunningProcess>,
    log: Option<Arc<Mutex<BoundedLog>>>,
    drains: Vec<std::thread::JoinHandle<()>>,
    lifetime: ProcessLifetime,
    quiet: bool,
}

#[derive(Clone, Copy)]
enum ProcessLifetime {
    Job,
    ParentPipe,
    Leader,
}

struct RunningProcess {
    child: Box<dyn ChildWrapper>,
    pid: u32,
    started: Instant,
    _parent_pipe: Option<PipeWriter>,
}

struct SupervisedProcess {
    process: ManagedProcess,
    restart: RestartPolicy,
}

impl SupervisedProcess {
    fn new() -> Self {
        Self {
            process: ManagedProcess::empty(),
            restart: RestartPolicy::new(Instant::now()),
        }
    }

    fn poll(&mut self, label: &str) -> Result<Option<u32>> {
        let started = self.process.running.as_ref().map(|child| child.started);
        let pid = self.process.pid();
        if let (None, Some(started)) = (pid, started) {
            let delay = self.restart.failed(Instant::now(), started.elapsed());
            bail!("{label} stopped. Next attempt in {} s.", delay.as_secs());
        }
        Ok(pid)
    }

    fn start(&mut self, command: Command, log_path: &Path) -> Result<()> {
        if self.restart.ready(Instant::now()) {
            self.process.spawn_at(command, log_path).map_err(|error| {
                let delay = self.restart.failed(Instant::now(), Duration::ZERO);
                error.context(format!(
                    "Starting {}. Next attempt in {} s.",
                    log_path.display(),
                    delay.as_secs()
                ))
            })?;
        }
        Ok(())
    }
}

pub struct SharedHost {
    image_tunnel: Option<ImageTunnel>,
    endpoint: url::Url,
    oauth_authority: url::Url,
    ngrok: PathBuf,
    gateway: SupervisedProcess,
    tunnel: SupervisedProcess,
    readiness_file: PathBuf,
    readiness_token: String,
    log_dir: PathBuf,
    setup: Option<crate::setup::HostSettings>,
}

struct ImageTunnel {
    origin: String,
    exe: PathBuf,
    config: PathBuf,
    child: SupervisedProcess,
}

impl ImageTunnel {
    fn configured(root: &Path, endpoint: &url::Url) -> Option<Self> {
        #[derive(Deserialize)]
        struct OptIn {
            gateway: String,
            origin: String,
        }
        let opt: OptIn = serde_json::from_slice(&fs::read(root.join("gemini-images.json")).ok()?).ok()?;
        let origin = crate::shared_auth::https_origin(&opt.origin).ok()?;
        let exe = PathBuf::from(env::var_os("ProgramFiles(x86)")?).join("cloudflared/cloudflared.exe");
        let config = root.join("gemini-images.yml");
        if &crate::shared_auth::https_origin(&opt.gateway).ok()? != endpoint
            || origin.path() != "/" || origin.domain().is_none() || origin.port().is_some()
            || origin == *endpoint || !exe.is_file() || !config.is_file() {
            return None;
        }
        let mut child = SupervisedProcess::new();
        child.process.quiet = true;
        Some(Self { origin: origin.to_string(), exe, config, child })
    }

    fn maintain(&mut self, log_dir: &Path) -> Result<()> {
        if self.child.poll("Image tunnel")?.is_none() {
            let mut cmd = Command::new(&self.exe);
            cmd.args(["tunnel", "--config"]).arg(&self.config)
                .args(["--loglevel", "fatal", "run"]);
            self.child.start(cmd, &log_dir.join("image-tunnel.log"))?;
        }
        Ok(())
    }
}

// Only the supervising GUI may talk to its own Release server's PIN panel.
pub(crate) static PIN_SERVER_PID: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

fn pin_device(root: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(root.join("shared-pin-device.txt")).ok()?;
    let id = raw.trim();
    (crate::shared::device_id_valid(id)
        && root
            .join("SharedGateway")
            .join(format!("{id}.desktop-only"))
            .is_file())
    .then(|| id.to_owned())
}

impl SharedHost {
    pub fn start(endpoint: &str) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Settings {
            oauth_authority: String,
            ngrok_path: PathBuf,
        }

        let endpoint = crate::shared_auth::https_origin(endpoint)?;
        let setup = crate::setup::load_host()?;
        let settings = if let Some(saved) = &setup {
            ensure!(
                saved.origin()? == endpoint,
                "The address differs from the committed Setup Wizard host"
            );
            Settings {
                oauth_authority: saved.issuer.clone(),
                ngrok_path: saved.ngrok.clone(),
            }
        } else {
            let settings_path = rust_data().join("shared-host.json");
            serde_json::from_slice(
                &fs::read(&settings_path)
                    .with_context(|| format!("Read {}", settings_path.display()))?,
            )
            .context("Read Shared Gateway host settings")?
        };
        let oauth_authority = crate::shared_auth::https_origin(&settings.oauth_authority)?;
        ensure!(
            endpoint.path() == "/" && oauth_authority.path() == "/",
            "Shared Gateway and OAuth addresses must be HTTPS origins"
        );
        ensure!(
            settings.ngrok_path.is_absolute() && settings.ngrok_path.is_file(),
            "Set ngrokPath to the installed ngrok executable"
        );
        let log_dir = rust_data().join("logs");
        fs::create_dir_all(&log_dir)?;
        let mut tunnel = SupervisedProcess::new();
        tunnel.process.quiet = setup.is_some();
        Ok(Self {
            image_tunnel: if setup.is_none() && !cfg!(debug_assertions) {
                ImageTunnel::configured(&rust_data(), &endpoint)
            } else { None },
            endpoint,
            oauth_authority,
            ngrok: settings.ngrok_path,
            gateway: SupervisedProcess::new(),
            tunnel,
            readiness_file: rust_data().join("instance-locks/shared-gateway-ready"),
            readiness_token: String::new(),
            log_dir,
            setup,
        })
    }

    pub fn endpoint(&self) -> &str {
        self.endpoint.as_str()
    }

    pub fn is_setup_managed(&self) -> bool {
        self.setup.is_some()
    }

    pub fn keep_running(&mut self) -> Result<()> {
        if let Some(current) = &self.setup
            && let Some(saved) = crate::setup::load_host()?
            && current != &saved
        {
            ensure!(
                saved.origin()? == self.endpoint && saved.issuer == current.issuer,
                "A different origin or issuer needs an explicit gateway migration"
            );
            self.tunnel.process.stop()?;
            self.ngrok = saved.ngrok.clone();
            self.setup = Some(saved);
            self.tunnel.restart = RestartPolicy::new(Instant::now());
        }
        self.reconcile(Self::gateway_command, Self::tunnel_command)
    }

    fn reconcile(
        &mut self,
        gateway_command: impl FnOnce(&Self) -> Result<Command>,
        tunnel_command: impl FnOnce(&Self) -> Result<Command>,
    ) -> Result<()> {
        let gateway = self.gateway.poll("Shared Gateway");
        if !matches!(gateway, Ok(Some(_))) {
            PIN_SERVER_PID.store(0, std::sync::atomic::Ordering::Release);
            if let Some(images) = &mut self.image_tunnel {
                let _ = images.child.process.stop();
            }
            self.tunnel.process.stop()?;
            gateway?;
            if !self.gateway.restart.ready(Instant::now()) {
                return Ok(());
            }
            self.readiness_token = uuid::Uuid::new_v4().to_string();
            self.gateway.start(
                gateway_command(self)?,
                &self.log_dir.join("shared-gateway.log"),
            )?;
            if let Some(child) = &self.gateway.process.running {
                PIN_SERVER_PID.store(child.pid, std::sync::atomic::Ordering::Release);
            }
            return Ok(());
        }
        if !fs::read_to_string(&self.readiness_file)
            .is_ok_and(|token| token == self.readiness_token)
        {
            let started = self.gateway.process.running.as_ref().unwrap().started;
            if started.elapsed() >= Duration::from_secs(60) {
                self.gateway.process.stop()?;
                let delay = self.gateway.restart.failed(Instant::now(), Duration::ZERO);
                bail!(
                    "Shared Gateway startup timed out. Next attempt in {} s.",
                    delay.as_secs()
                );
            }
            return Ok(());
        }
        if self.tunnel.poll("Shared tunnel")?.is_none() && self.tunnel.restart.ready(Instant::now())
        {
            self.tunnel.start(
                tunnel_command(self)?,
                &self.log_dir.join("shared-ngrok.log"),
            )?;
        }
        if let Some(images) = &mut self.image_tunnel {
            // An auxiliary image tunnel outage must not stop the primary gateway.
            let _ = images.maintain(&self.log_dir);
        }
        Ok(())
    }

    const LISTEN: &str = "127.0.0.1:5230";

    fn gateway_command(&self) -> Result<Command> {
        let mut command = Command::new(env::current_exe()?);
        if let Some(images) = &self.image_tunnel {
            command.env("AGENTBRIDGE_GEMINI_SCREENSHOT_URLS", "1")
                .env("AGENTBRIDGE_GEMINI_IMAGE_ORIGIN", &images.origin);
        }
        if !cfg!(debug_assertions) {
            command
                .env_remove("AGENTBRIDGE_PIN_DEVICE")
                .env_remove("AGENTBRIDGE_PIN_GUI_PID");
            if self.setup.is_none()
                && let Some(id) = pin_device(&rust_data())
            {
                command
                    .env("AGENTBRIDGE_PIN_DEVICE", id)
                    .env("AGENTBRIDGE_PIN_GUI_PID", std::process::id().to_string());
            }
        }
        command.env_remove("AGENTBRIDGE_PIN_ONLY");
        let local_device = self.setup.as_ref().and_then(|host| host.pin_device.as_ref());
        if let Some(id) = local_device {
            command.env_remove("AGENTBRIDGE_SETUP_READ_ONLY")
                .env_remove("AGENTBRIDGE_GEMINI_SCREENSHOT_URLS")
                .env("AGENTBRIDGE_PIN_ONLY", "1")
                .env("AGENTBRIDGE_PIN_DEVICE", id)
                .env("AGENTBRIDGE_PIN_GUI_PID", std::process::id().to_string());
        } else if self.setup.is_some() {
            command.env("AGENTBRIDGE_SETUP_READ_ONLY", "1");
        } else {
            command.env_remove("AGENTBRIDGE_SETUP_READ_ONLY");
        }
        command
            .arg("shared-server")
            .env("AGENTBRIDGE_SHARED_LISTEN", Self::LISTEN)
            .env("AGENTBRIDGE_SHARED_READY_FILE", &self.readiness_file)
            .env("AGENTBRIDGE_SHARED_READY_TOKEN", &self.readiness_token)
            .env("Security__PublicBaseUrl", self.endpoint.as_str())
            .env("Security__OAuth__Authority", self.oauth_authority.as_str())
            .env(
                "Security__OAuth__Audience",
                self.endpoint.join("mcp")?.as_str(),
            )
            .env(
                "SharedGateway__DeviceStorePath",
                if local_device.is_some() {
                    rust_data().join("setup/pin-only/devices.json")
                } else if self.setup.is_some() {
                    rust_data().join("setup/devices.json")
                } else {
                    crate::shared_store::default_path()
                },
            );
        Ok(command)
    }

    fn tunnel_command(&self) -> Result<Command> {
        let mut command = Command::new(&self.ngrok);
        command
            .args(["http", &format!("http://{}", Self::LISTEN)])
            .args(["--url", &self.endpoint.origin().ascii_serialization()])
            .args(["--inspect=false", "--log=stdout", "--log-level=warn"]);
        if let Some(setup) = &self.setup {
            let secret = setup.authtoken()?;
            command
                .env("NGROK_AUTHTOKEN", secret.as_str())
                .arg("--config")
                .arg(crate::setup::ngrok_config()?);
        }
        Ok(command)
    }
}

impl ManagedProcess {
    pub fn empty() -> Self {
        Self::new(ProcessLifetime::Job)
    }

    pub fn gateway_agent() -> Self {
        Self::new(ProcessLifetime::ParentPipe)
    }

    pub fn legacy_agent() -> Self {
        Self::new(ProcessLifetime::Leader)
    }

    fn new(lifetime: ProcessLifetime) -> Self {
        Self {
            running: None,
            log: None,
            drains: Vec::new(),
            lifetime,
            quiet: false,
        }
    }

    pub fn pid(&mut self) -> Option<u32> {
        let running = self.running.as_mut()?;
        let leader = match self.lifetime {
            ProcessLifetime::Job => running.child.inner_mut(),
            _ => running.child.as_mut(),
        };
        if !matches!(leader.try_wait(), Ok(Some(_))) {
            return Some(running.pid);
        }
        self.running = None;
        None
    }

    pub fn start_rust(&mut self, endpoint: &str, config: &Path, desktop: bool) -> Result<u32> {
        if let Some(pid) = self.pid() {
            return Ok(pid);
        }
        let mut command = Command::new(env::current_exe()?);
        command
            .arg("gateway")
            .arg("--gateway-url")
            .arg(endpoint)
            .env_remove(compat::TOKEN_ENV);
        if desktop {
            command.arg("--desktop");
        }
        if config.is_file() {
            command.arg("--config").arg(config);
        }
        if Profile::load()?.is_some_and(|profile| {
            compat::validate_url(endpoint).is_ok_and(|base| profile.matches(&base))
        }) {
            return self.spawn(command, "windows-agent.log");
        }
        let id = env::var("COMPUTERNAME")
            .unwrap_or_else(|_| "windows".into())
            .to_ascii_lowercase();
        command
            .env("Agent__DeviceId", format!("{id}-rust"))
            .env("Agent__DisplayName", "AgentBridge Rust");
        self.start(command, endpoint, "windows-agent.log")
    }

    pub fn start_android(&mut self, endpoint: &str, adb: &Path, serial: &str) -> Result<u32> {
        ensure!(
            !serial.trim().is_empty(),
            "Chọn thiết bị Android đang kết nối"
        );
        let executable = legacy_binary("android")?;
        let mut command = Command::new(&executable);
        command
            .current_dir(
                executable
                    .parent()
                    .context("Android Agent không có thư mục")?,
            )
            .env("AndroidAdb__GatewayUrl", endpoint)
            .env("AndroidAdb__AdbPath", adb)
            .env("AndroidAdb__Serial", serial)
            .env("AGENTBRIDGE_MANAGED_RUNTIME", "1");
        self.start(command, endpoint, "android-agent.log")
    }

    fn start(&mut self, mut command: Command, endpoint: &str, log_name: &str) -> Result<u32> {
        if let Some(pid) = self.pid() {
            return Ok(pid);
        }
        let base = compat::validate_url(endpoint)?;
        command.env_remove(compat::TOKEN_ENV);
        let token = env::var_os("LOCALMCP_AGENT_TOKEN").filter(|value| !value.is_empty());
        let token = match token {
            Some(value) => Some(value),
            None if base.as_str() == format!("{DEFAULT_GATEWAY}/") => {
                read_local_token()?.map(Into::into)
            }
            None => None,
        };
        if let Some(token) = token {
            command
                .env("AgentSecurity__AuthenticationEnabled", "true")
                .env(
                    "AgentSecurity__TokenEnvironmentVariable",
                    "LOCALMCP_AGENT_TOKEN",
                )
                .env("LOCALMCP_AGENT_TOKEN", token);
        } else {
            ensure!(is_loopback(&base), "Gateway từ xa cần LOCALMCP_AGENT_TOKEN");
        }
        self.spawn(command, log_name)
    }

    fn spawn(&mut self, command: Command, log_name: &str) -> Result<u32> {
        let directory = rust_data().join("logs");
        fs::create_dir_all(&directory)?;
        self.spawn_at(command, &directory.join(log_name))
    }

    fn spawn_at(&mut self, mut command: Command, log_path: &Path) -> Result<u32> {
        if let Some(pid) = self.pid() {
            return Ok(pid);
        }
        self.drains.retain(|thread| !thread.is_finished());
        ensure!(
            self.drains.len() <= 2,
            "Previous managed process logs are still draining"
        );
        let log = if self.quiet {
            None
        } else {
            Some(match &self.log {
                Some(log) => log.clone(),
                None => {
                    let log = Arc::new(Mutex::new(BoundedLog::open(log_path.to_owned())?));
                    self.log = Some(log.clone());
                    log
                }
            })
        };
        // A desktop agent may intentionally launch applications that outlive
        // it. A parent-only pipe avoids putting those apps in the GUI's job.
        let parent_pipe = if matches!(self.lifetime, ProcessLifetime::ParentPipe) {
            let (reader, writer) = std::io::pipe()?;
            command
                .stdin(reader)
                .env(crate::lifecycle::PARENT_PIPE_ENV, "1");
            Some(writer)
        } else {
            command.stdin(Stdio::null());
            None
        };
        if self.quiet {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        } else {
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
        }
        let mut wrap = CommandWrap::from(tokio::process::Command::from(command));
        wrap.wrap(CreationFlags(CREATE_NO_WINDOW)).wrap(KillOnDrop);
        if matches!(self.lifetime, ProcessLifetime::Job) {
            wrap.wrap(JobObject);
        }
        let mut child = wrap.spawn()?;
        let pid = child.id().context("Managed child did not expose a PID")?;
        if let Some(log) = log {
            for pipe in [
                child
                    .stdout()
                    .take()
                    .context("Managed child stdout")?
                    .into_owned_handle()?,
                child
                    .stderr()
                    .take()
                    .context("Managed child stderr")?
                    .into_owned_handle()?,
            ] {
                self.drains
                    .push(BoundedLog::drain(log.clone(), fs::File::from(pipe))?);
            }
        }
        self.running = Some(RunningProcess {
            child,
            pid,
            started: Instant::now(),
            _parent_pipe: parent_pipe,
        });
        Ok(pid)
    }

    pub fn stop(&mut self) -> Result<()> {
        if self.pid().is_none() {
            return Ok(());
        }
        let Some(running) = &mut self.running else {
            return Ok(());
        };
        running.child.start_kill()?;
        // Wait briefly so immediate manual restart does not race the device lock.
        let deadline = Instant::now() + Duration::from_secs(1);
        let leader = match self.lifetime {
            ProcessLifetime::Job => running.child.inner_mut(),
            _ => running.child.as_mut(),
        };
        while leader.try_wait()?.is_none() {
            ensure!(
                Instant::now() < deadline,
                "Managed process is still stopping"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        self.running = None;
        Ok(())
    }
}

fn read_local_token() -> Result<Option<String>> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use windows::Win32::{
        Foundation::{HLOCAL, LocalFree},
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
        },
    };
    let Some(mut encrypted) = optional_file(&legacy_data().join("runtime-token.bin"))? else {
        return Ok(None);
    };
    ensure!(
        encrypted.len() <= 8192,
        "Tệp token AgentBridge không hợp lệ"
    );
    fn blob(bytes: &mut [u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: bytes.len() as u32,
            pbData: bytes.as_mut_ptr(),
        }
    }
    let mut entropy = *b"AgentBridge.GatewayAgentToken.v1";
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &blob(&mut encrypted),
            None,
            Some(&blob(&mut entropy)),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
        .context("Không mở được token AgentBridge của người dùng này")?;
        if output.pbData.is_null() {
            bail!("Token AgentBridge trống");
        }
        let data = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let token = if data.len() == 32 {
            Some(STANDARD.encode(&*data))
        } else {
            None
        };
        for byte in data {
            std::ptr::write_volatile(byte, 0);
        }
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        token
            .context("Độ dài token AgentBridge không hợp lệ")
            .map(Some)
    }
}

pub fn runtime_rows() -> Result<Vec<Vec<String>>> {
    let response =
        crate::desktop::execute("ProcessListCommand", serde_json::json!({"maxResults":1000}))
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let mut rows = Vec::new();
    let Some(processes) = response["processes"].as_array() else {
        return Ok(rows);
    };
    for entry in processes {
        let name = entry["processName"].as_str().unwrap_or_default();
        let lower = name.to_ascii_lowercase();
        let role = match lower.as_str() {
            "agentbridge" => "Rust",
            "agentbridge.desktop" => "Control center .NET",
            "localmcp.gateway" => "Gateway",
            "localmcp.agent.windows" => "Windows Agent",
            "localmcp.agent.androidadb" => "Android Agent",
            "ngrok" | "cloudflared" => "Tunnel",
            "adb" => "Android ADB",
            _ => continue,
        };
        rows.push(vec![
            role.into(),
            entry["processId"].to_string(),
            name.into(),
            entry["sessionId"]
                .as_u64()
                .map_or_else(|| "—".into(), |id| id.to_string()),
        ]);
    }
    Ok(rows)
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AndroidSettings {
    #[serde(default)]
    pub adb_path: String,
    #[serde(default)]
    pub device_ip: String,
    pub pairing_port: Option<u16>,
    pub connection_port: Option<u16>,
}

impl AndroidSettings {
    pub fn load() -> Self {
        let filename = "android-adb.json";
        optional_file(&rust_data().join(filename))
            .and_then(|local| match local {
                Some(bytes) => Ok(Some(bytes)),
                None => optional_file(&legacy_data().join(filename)),
            })
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }
}

pub fn resolve_adb(configured: &str) -> Result<PathBuf> {
    if !configured.trim().is_empty() {
        let path = PathBuf::from(configured.trim());
        ensure!(
            path.is_absolute()
                && path.is_file()
                && path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| name.eq_ignore_ascii_case("adb.exe")),
            "Chọn đường dẫn tuyệt đối tới adb.exe"
        );
        return Ok(path);
    }
    let local = data_path("Android");
    let mut candidates = vec![
        local.join("Sdk/platform-tools/adb.exe"),
        local.join("platform-tools/adb.exe"),
    ];
    for name in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(root) = env::var_os(name) {
            candidates.push(PathBuf::from(root).join("platform-tools/adb.exe"));
        }
    }
    if let Some(path) = env::var_os("PATH") {
        candidates.extend(
            env::split_paths(&path)
                .filter(|path| path.is_absolute())
                .map(|path| path.join("adb.exe")),
        );
    }
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .context("Chưa tìm thấy adb.exe")
}

pub fn adb_endpoint(address: &str, port: &str) -> Result<String> {
    let ip = address
        .trim()
        .parse::<IpAddr>()
        .context("Nhập địa chỉ IP từ mục Wireless debugging")?;
    let port = port
        .trim()
        .parse::<u16>()
        .context("Port phải từ 1 đến 65535")?;
    ensure!(port != 0, "Port phải từ 1 đến 65535");
    Ok(std::net::SocketAddr::new(ip, port).to_string())
}

pub async fn adb(path: &Path, args: &[&str], input: Option<String>) -> Result<String> {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        process::Command,
    };
    let mut command = Command::new(path);
    command
        .args(args)
        .creation_flags(HIDDEN)
        .kill_on_drop(true)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().context("Không khởi động được ADB")?;
    let mut stdout = child
        .stdout
        .take()
        .context("ADB không có stdout")?
        .take(131_072);
    let mut stderr = child
        .stderr
        .take()
        .context("ADB không có stderr")?
        .take(131_072);
    let mut out = Vec::new();
    let mut err = Vec::new();
    let result = tokio::time::timeout(Duration::from_secs(20), async {
        if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
            stdin.write_all(input.as_bytes()).await?;
        }
        let (status, _, _) = tokio::try_join!(
            child.wait(),
            stdout.read_to_end(&mut out),
            stderr.read_to_end(&mut err)
        )?;
        Ok::<_, std::io::Error>(status)
    })
    .await
    .context("ADB không phản hồi sau 20 giây")??;
    let stdout = String::from_utf8_lossy(&out);
    let stderr = String::from_utf8_lossy(&err);
    let detail = if stdout.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    ensure!(
        result.success(),
        "ADB lỗi: {}",
        detail.chars().take(500).collect::<String>()
    );
    Ok(detail.to_owned())
}

pub async fn adb_devices(path: &Path) -> Result<Vec<Vec<String>>> {
    let output = adb(path, &["devices", "-l"], None).await?;
    Ok(output
        .lines()
        .filter_map(|line| line.trim().split_once('\t'))
        .map(|(serial, details)| {
            let (state, info) = details
                .trim()
                .split_once(' ')
                .unwrap_or((details.trim(), ""));
            vec![serial.into(), state.into(), info.trim().into()]
        })
        .collect())
}

pub async fn save_assignments(
    endpoint: &str,
    expected: &BTreeMap<String, String>,
    assignments: &BTreeMap<String, String>,
    limit: usize,
) -> Result<()> {
    for shard in ["A", "B"] {
        ensure!(
            assignments
                .values()
                .filter(|entry| entry.as_str() == shard)
                .count()
                <= limit,
            "Kết nối {shard} vượt giới hạn {limit} công cụ"
        );
    }
    let (base, http) = local_api(endpoint)?;
    let url = base.join("api/tools/visibility")?;
    let existing: Value = get_json(&http, url.clone()).await?;
    let latest = assignment_map(existing["toolAssignments"].clone());
    ensure!(
        &latest == expected,
        "Cài đặt đã thay đổi bên ngoài. Hãy làm mới trước khi áp dụng."
    );
    let response = http
        .put(url)
        .timeout(Duration::from_secs(5))
        .json(&serde_json::json!({
            "mode": existing["mode"].as_str().unwrap_or("all"),
            "enabledTools": assignments.keys().collect::<Vec<_>>(),
            "toolAssignments": assignments
        }))
        .send()
        .await?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.json::<Value>().await.unwrap_or_default();
        bail!(
            "Gateway từ chối cấu hình {status} · {}",
            body["message"].as_str().unwrap_or("")
        );
    }
    Ok(())
}

pub fn assignment_map(value: Value) -> BTreeMap<String, String> {
    serde_json::from_value::<BTreeMap<String, String>>(value)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(name, shard)| {
            ["A", "B"]
                .into_iter()
                .find(|valid| valid.eq_ignore_ascii_case(&shard))
                .map(|valid| (name, valid.into()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn supervised_pin_requires_opt_in_and_desktop_only() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let file = root.join("shared-pin-device.txt");
        let id = "device-0123456789abcdef0123456789abcdef";
        assert!(pin_device(root).is_none());
        fs::write(&file, id)?;
        assert!(pin_device(root).is_none());
        fs::create_dir(root.join("SharedGateway"))?;
        fs::write(root.join(format!("SharedGateway/{id}.desktop-only")), "")?;
        assert_eq!(pin_device(root).as_deref(), Some(id));
        fs::write(&file, "../other")?;
        assert!(pin_device(root).is_none());
        Ok(())
    }

    const HANDOFF_FIXTURE: &str = "AGENTBRIDGE_TEST_HANDOFF_FIXTURE";
    const HANDOFF_ROOT: &str = "AGENTBRIDGE_TEST_HANDOFF_ROOT";
    const HANDOFF_ORIGIN: &str = "https://handoff.example.test/";

    struct HandoffChild(std::process::Child);

    impl Drop for HandoffChild {
        fn drop(&mut self) {
            if !matches!(self.0.try_wait(), Ok(Some(_))) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    fn handoff_fixture(root: &Path, role: &str) -> Result<Command> {
        let mut command = Command::new(env::current_exe()?);
        command
            .args(["--exact", "control_center::tests::handoff_process_fixture"])
            .env(HANDOFF_FIXTURE, role)
            .env(HANDOFF_ROOT, root)
            .stdout(Stdio::null());
        Ok(command)
    }

    #[tokio::test]
    async fn handoff_process_fixture() -> Result<()> {
        use crate::gui_handoff::{Handoff, Launch, origin};
        let Some(role) = env::var(HANDOFF_FIXTURE).ok() else {
            return Ok(());
        };
        let root = PathBuf::from(env::var_os(HANDOFF_ROOT).context("Isolated data root")?);
        if role == "client" || role == "recovery" {
            let handoff = Handoff::new(&root.join("owner.lock"))?;
            let launch = handoff.launch(Some(&origin(HANDOFF_ORIGIN)?))?;
            ensure!(
                match role.as_str() {
                    "client" => matches!(launch, Launch::Forwarded),
                    _ => matches!(launch, Launch::Owner(_)),
                },
                "Unexpected result for {role}"
            );
            return Ok(());
        }
        if role == "owner" {
            let handoff = Handoff::new(&root.join("owner.lock"))?;
            let Launch::Owner(_owner) = handoff.launch(None)? else {
                bail!("Fixture could not acquire ownership");
            };
            let listener = handoff.listen(|| true)?;
            fs::write(root.join("owner"), b"ready")?;
            // Leave the handoff unacknowledged until the test kills this owner.
            let deadline = Instant::now() + Duration::from_secs(10);
            let _pending = loop {
                if let Ok(request) = listener.requests.try_recv() {
                    break request;
                }
                ensure!(Instant::now() < deadline, "No pending handoff");
                tokio::time::sleep(Duration::from_millis(15)).await;
            };
            fs::write(root.join("pending"), b"ready")?;
            tokio::time::sleep(Duration::from_secs(20)).await;
            return Ok(());
        }
        let mut observed = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join(&role))?;
        writeln!(observed, "{}", std::process::id())?;
        if role == "gateway" {
            fs::write(
                root.join("ready"),
                env::var("AGENTBRIDGE_SHARED_READY_TOKEN")?,
            )?;
        }
        if role == "agent" {
            tokio::time::timeout(Duration::from_secs(20), crate::lifecycle::parent_closed())
                .await??;
        } else {
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn handoff_ordinary_gui_then_autostart_activates_one_supervisor_and_role_processes()
    -> Result<()> {
        verify_handoff_order(false).await
    }

    #[tokio::test]
    async fn handoff_autostart_then_ordinary_gui_keeps_one_supervisor_and_role_processes()
    -> Result<()> {
        verify_handoff_order(true).await
    }

    async fn verify_handoff_order(host_first: bool) -> Result<()> {
        use crate::gui_handoff::{Handoff, HostActivation, Launch, origin};
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let path = root.join("owner.lock");
        let origin = origin(HANDOFF_ORIGIN)?;
        let handoff = Handoff::new(&path)?;
        let Launch::Owner(_owner) = handoff.launch(host_first.then_some(&origin))? else {
            bail!("Fixture could not acquire ownership");
        };
        if host_first {
            assert!(matches!(
                Handoff::new(&path)?.launch(None)?,
                Launch::Existing
            ));
        }
        let mut clients = (0..6)
            .map(|_| Ok(HandoffChild(handoff_fixture(root, "client")?.spawn()?)))
            .collect::<Result<Vec<_>>>()?;
        if !host_first {
            // Model an owner still creating its window while autostart arrives.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let (wake, woken) = std::sync::mpsc::channel();
        let listener = handoff.listen(move || wake.send(()).is_ok())?;
        let mut activation = HostActivation::default();
        let mut starts = 0;
        let mut agent = ManagedProcess::gateway_agent();
        let agent_pid = agent.spawn_at(handoff_fixture(root, "agent")?, &root.join("agent.log"))?;
        let mut start_host = |origin: &url::Url| {
            starts += 1;
            Ok(SharedHost {
                image_tunnel: None,
                endpoint: origin.clone(),
                oauth_authority: origin.clone(),
                ngrok: PathBuf::new(),
                gateway: SupervisedProcess::new(),
                tunnel: SupervisedProcess::new(),
                readiness_file: root.join("ready"),
                readiness_token: String::new(),
                log_dir: root.to_owned(),
                setup: None,
            })
        };
        if host_first {
            assert!(activation.activate(origin.clone(), &mut start_host)?);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            while woken.try_recv().is_ok() {
                let request = listener.requests.try_recv()?;
                if !request.reply.is_closed() {
                    let result = activation.activate(request.origin, &mut start_host);
                    let _ = request.reply.send(result.is_ok());
                    result?;
                }
            }
            if let Some(host) = activation.host_mut() {
                host.reconcile(
                    |host| {
                        let mut command = handoff_fixture(root, "gateway")?;
                        command.env("AGENTBRIDGE_SHARED_READY_TOKEN", &host.readiness_token);
                        Ok(command)
                    },
                    |_| handoff_fixture(root, "tunnel"),
                )?;
            }
            let exited = clients
                .iter_mut()
                .map(|client| client.0.try_wait())
                .collect::<io::Result<Vec<_>>>()?;
            if exited.iter().all(Option::is_some)
                && fs::read_to_string(root.join("tunnel")).is_ok_and(|pid| pid.ends_with('\n'))
            {
                for result in exited.into_iter().flatten() {
                    ensure!(result.success(), "Handoff client failed");
                }
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "Fixture did not complete its handoff"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(starts, 1);
        let host = activation.host_mut().context("One supervisor")?;
        for (role, pid) in [
            ("agent", Some(agent_pid)),
            ("gateway", host.gateway.process.pid()),
            ("tunnel", host.tunnel.process.pid()),
        ] {
            assert_eq!(
                fs::read_to_string(root.join(role))?
                    .lines()
                    .collect::<Vec<_>>(),
                [pid.context("Role process still running")?.to_string()],
                "Expected exactly one launch for {role}"
            );
        }
        Ok(())
    }

    #[test]
    fn pending_handoff_can_take_ownership_after_the_gui_crashes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let mut owner = HandoffChild(handoff_fixture(root, "owner")?.spawn()?);
        let recovery = (|| -> Result<_> {
            let end = Instant::now() + Duration::from_secs(5);
            while !root.join("owner").exists() {
                ensure!(
                    Instant::now() < end,
                    "Fixture owner did not open its listener"
                );
                std::thread::sleep(Duration::from_millis(15));
            }
            let client = HandoffChild(handoff_fixture(root, "recovery")?.spawn()?);
            while !root.join("pending").exists() {
                ensure!(
                    Instant::now() < end,
                    "Fixture client did not send a handoff"
                );
                std::thread::sleep(Duration::from_millis(15));
            }
            Ok(client)
        })();
        let stopped = owner.0.kill().and_then(|()| owner.0.wait());
        let status = recovery?.0.wait()?;
        stopped?;
        ensure!(status.success(), "Pending client did not take ownership");
        Ok(())
    }

    fn long_lived_fixture() -> Command {
        let mut command = Command::new("ping.exe");
        command.args(["-n", "20", "127.0.0.1"]);
        command
    }

    #[tokio::test]
    async fn managed_process_starts_and_stops_idempotently_and_recovers_from_exit() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let log = directory.path().join("fixture.log");
        let mut process = ManagedProcess::empty();
        let pid = process.spawn_at(long_lived_fixture(), &log)?;
        assert_eq!(process.spawn_at(long_lived_fixture(), &log)?, pid);
        process.stop()?;
        process.stop()?;
        assert_eq!(process.pid(), None);

        let mut crash = Command::new("cmd.exe");
        crash.args(["/d", "/c", "exit", "31"]);
        process.spawn_at(crash, &log)?;
        let end = Instant::now() + Duration::from_secs(5);
        while process.pid().is_some() {
            ensure!(Instant::now() < end, "Crash fixture did not exit");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let recovered = process.spawn_at(long_lived_fixture(), &log)?;
        assert_eq!(process.pid(), Some(recovered));
        process.stop()
    }

    const PARENT_FIXTURE_DIR: &str = "AGENTBRIDGE_TEST_MANAGED_PARENT_DIR";
    const PARENT_FIXTURE_PIPE: &str = "AGENTBRIDGE_TEST_MANAGED_PARENT_PIPE";

    #[tokio::test]
    async fn managed_process_pipe_fixture() -> Result<()> {
        if env::var_os(PARENT_FIXTURE_PIPE).is_some() {
            crate::lifecycle::parent_closed().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn managed_process_parent_fixture() -> Result<()> {
        let Some(directory) = env::var_os(PARENT_FIXTURE_DIR).map(PathBuf::from) else {
            return Ok(());
        };
        let _lock = crate::lifecycle::try_lock(&directory.join("owner.lock"))?
            .context("Acquire fixture lock")?;
        let (mut process, command) = if env::var_os(PARENT_FIXTURE_PIPE).is_some() {
            let mut command = Command::new(env::current_exe()?);
            command.args([
                "--exact",
                "control_center::tests::managed_process_pipe_fixture",
            ]);
            (ManagedProcess::gateway_agent(), command)
        } else {
            (ManagedProcess::empty(), long_lived_fixture())
        };
        let pid = process.spawn_at(command, &directory.join("fixture.log"))?;
        fs::write(directory.join("pid"), pid.to_string())?;
        tokio::time::sleep(Duration::from_secs(15)).await;
        Ok(())
    }

    #[test]
    fn killing_parent_terminates_managed_child_and_releases_ownership() -> Result<()> {
        verify_parent_crash(false)
    }

    #[test]
    fn gateway_agent_observes_parent_crash_over_the_pipe() -> Result<()> {
        verify_parent_crash(true)
    }

    fn verify_parent_crash(use_pipe: bool) -> Result<()> {
        use windows::Win32::{
            Foundation::{CloseHandle, WAIT_OBJECT_0},
            System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
        };
        let directory = tempfile::tempdir()?;
        let mut command = Command::new(env::current_exe()?);
        command
            .args([
                "--exact",
                "control_center::tests::managed_process_parent_fixture",
            ])
            .env(PARENT_FIXTURE_DIR, directory.path())
            .env_remove(PARENT_FIXTURE_PIPE)
            .stdout(Stdio::null());
        if use_pipe {
            command.env(PARENT_FIXTURE_PIPE, "1");
        }
        let mut parent = command.spawn()?;
        let observed = (|| -> Result<_> {
            let end = Instant::now() + Duration::from_secs(5);
            let pid = loop {
                if let Ok(pid) = fs::read_to_string(directory.path().join("pid"))
                    && let Ok(pid) = pid.parse()
                {
                    break pid;
                }
                ensure!(
                    Instant::now() < end,
                    "Managed parent fixture failed to start"
                );
                std::thread::sleep(Duration::from_millis(20));
            };
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid)? };
            Ok(handle)
        })();
        let lock = directory.path().join("owner.lock");
        let owned_before_crash = crate::lifecycle::try_lock(&lock);
        let stopped = parent.kill().and_then(|()| parent.wait());
        let handle = observed?;
        let wait = unsafe { WaitForSingleObject(handle, 5_000) };
        unsafe { CloseHandle(handle)? };
        stopped?;
        assert!(owned_before_crash?.is_none());
        assert_eq!(wait, WAIT_OBJECT_0);
        assert!(crate::lifecycle::try_lock(&lock)?.is_some());
        Ok(())
    }

    #[test]
    fn fixed_drive_cache_changes_only_on_explicit_refresh() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let cache = directory.path().join("fixed-drives.json");
        let detected = load_fixed_drives(&cache)?;
        assert_eq!(
            serde_json::from_slice::<Vec<char>>(&fs::read(&cache)?)?,
            detected
        );

        let saved = if detected.is_empty() {
            vec!['Z']
        } else {
            vec![]
        };
        let snapshot = serde_json::to_vec(&saved)?;
        fs::write(&cache, &snapshot)?;
        assert_eq!(load_fixed_drives(&cache)?, saved);
        assert_eq!(fs::read(&cache)?, snapshot);
        assert_eq!(refresh_fixed_drives(&cache)?, detected);
        assert_eq!(load_fixed_drives(&cache)?, detected);

        fs::write(&cache, b"broken")?;
        assert!(load_fixed_drives(&cache).is_err());
        assert_eq!(fs::read(&cache)?, b"broken");
        assert_eq!(refresh_fixed_drives(&cache)?, detected);
        Ok(())
    }

    #[test]
    fn workspace_save_preserves_other_sections_and_detects_external_changes() -> Result<()> {
        let temporary = tempfile::Builder::new()
            .prefix("agentbridge-control-test-")
            .tempdir_in(env!("CARGO_MANIFEST_DIR"))?;
        let path = temporary.path().join("native-config.json");
        let root = temporary.path().join("workspace");
        fs::create_dir(&root)?;
        fs::write(
            &path,
            r#"{"desktop":true,"gateway":{"url":"http://127.0.0.1:5227"}}"#,
        )?;
        let mut config = ConfigFile::load(path.clone())?;
        config.save(vec![WorkspaceConfig {
            alias: "work.area".into(),
            path: root,
            writable: false,
            description: Some("Test".into()),
        }])?;
        let persisted: Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(persisted["desktop"], true);
        assert_eq!(persisted["gateway"]["url"], DEFAULT_GATEWAY);
        assert_eq!(persisted["workspaces"][0]["alias"], "work.area");
        assert!(!ConfigFile::load(path.clone())?.workspaces[0].writable);
        fs::write(&path, r#"{"desktop":false}"#)?;
        assert!(config.save(Vec::new()).is_err());
        let unchanged: Value = serde_json::from_slice(&fs::read(path)?)?;
        assert_eq!(unchanged["desktop"], false);
        Ok(())
    }

    #[test]
    fn profile_save_preserves_workspaces_and_gateway_registration_settings() -> Result<()> {
        let directory = tempfile::Builder::new()
            .prefix("agentbridge-profile-save-")
            .tempdir_in(env!("CARGO_MANIFEST_DIR"))?;
        let path = directory.path().join("config.json");
        let roots =
            serde_json::json!([{"alias":"existing","path":directory.path(),"writable":false}]);
        fs::write(
            &path,
            serde_json::json!({
                "gateway":{"deviceId":"existing"},"workspaces":roots,"desktop":true
            })
            .to_string(),
        )?;
        let mut config = ConfigFile::load(path.clone())?;
        config.save_mcp_profile(crate::McpMode::Compat, Some(DEFAULT_GATEWAY), None)?;
        let profile: Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(profile["mcpMode"], "compat");
        assert_eq!(profile["gateway"]["url"], DEFAULT_GATEWAY);
        assert_eq!(profile["gateway"]["deviceId"], "existing");
        assert_eq!(profile["desktop"], true);
        assert_eq!(profile["workspaces"], roots);
        config.save_mcp_profile(crate::McpMode::Stdio, None, Some(false))?;
        let profile: Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(profile["mcpMode"], "stdio");
        assert_eq!(profile["desktop"], false);
        assert_eq!(profile["gateway"]["url"], DEFAULT_GATEWAY);
        Ok(())
    }

    #[test]
    fn assignment_reader_and_adb_target_match_original_forms() -> Result<()> {
        let assignments = assignment_map(serde_json::json!({
            "fs_read": "a", "window_list": "B", "clipboard_get": "None"
        }));
        assert_eq!(assignments.len(), 2);
        assert_eq!(assignments["fs_read"], "A");
        assert_eq!(assignments["window_list"], "B");
        assert_eq!(adb_endpoint("192.0.2.5", "37123")?, "192.0.2.5:37123");
        assert!(adb_endpoint("192.0.2.5", "0").is_err());
        assert!(adb_endpoint("192.0.2.5 && whoami", "1").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn assignments_use_gateway_put_and_reject_stale_baseline() -> Result<()> {
        use std::{
            io::{BufRead, BufReader, Read},
            net::{Ipv4Addr, TcpListener},
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let server = std::thread::spawn(move || -> Result<()> {
            for expect in ["GET", "PUT", "GET"] {
                let (mut stream, _) = listener.accept()?;
                stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                let mut input = BufReader::new(&mut stream);
                let mut request = String::new();
                input.read_line(&mut request)?;
                assert!(
                    request.starts_with(&format!("{expect} /api/tools/visibility ")),
                    "{request}"
                );
                let mut size = 0;
                loop {
                    let mut header = String::new();
                    if input.read_line(&mut header)? == 0 || header.trim().is_empty() {
                        break;
                    }
                    if let Some((name, length)) = header.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        size = length.trim().parse()?;
                    }
                }
                if expect == "PUT" {
                    let mut body = vec![0; size];
                    input.read_exact(&mut body)?;
                    let value: Value = serde_json::from_slice(&body)?;
                    assert_eq!(value["toolAssignments"], serde_json::json!({"fs_read":"B"}));
                    assert_eq!(value["mode"], "custom");
                }
                let body = if expect == "GET" {
                    r#"{"mode":"custom","toolAssignments":{"fs_read":"A"}}"#
                } else {
                    "{}"
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
            }
            Ok(())
        });
        let before = BTreeMap::from([("fs_read".into(), "A".into())]);
        let after = BTreeMap::from([("fs_read".into(), "B".into())]);
        save_assignments(&endpoint, &before, &after, 150).await?;
        let stale = save_assignments(&endpoint, &after, &before, 150)
            .await
            .unwrap_err();
        assert!(stale.to_string().contains("thay đổi"));
        server.join().expect("HTTP test worker")?;
        Ok(())
    }
}
