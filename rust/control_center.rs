use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fs,
    io::Write,
    net::IpAddr,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::Value;
use windows::{
    Win32::{
        Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives, GetVolumeNameForVolumeMountPointW},
        System::WindowsProgramming::DRIVE_FIXED,
    },
    core::PCWSTR,
};

use crate::{
    compat, external,
    files::{WorkspaceConfig, Workspaces},
    shared_profile::Profile,
};

pub const DEFAULT_GATEWAY: &str = "http://127.0.0.1:5227";
const HIDDEN: u32 = 0x0800_0000;

#[derive(Default)]
pub struct Overview {
    pub online: bool,
    pub shared: bool,
    pub devices: Vec<Device>,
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
        let activation = match &profile {
            Some(profile) => match profile.online(&client, &base).await {
                Ok(true) => "Windows Agent đã kết nối Shared",
                Ok(false) => "Máy đã ghép. Hãy chạy Windows Agent Rust.",
                Err(_) => "Gateway không xác nhận được liên kết của máy này.",
            },
            None => "Máy chưa ghép. Dùng lệnh agentbridge pair.",
        };
        let devices = profile.as_ref().map(|profile| Device {
            device_id: profile.device_id.clone(),
            label: env::var("COMPUTERNAME").unwrap_or_else(|_| "Máy này".into()),
        });
        return Ok(Overview {
            online: true,
            shared: true,
            devices: devices.into_iter().collect(),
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

fn optional_file(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Đọc {}", path.display())),
    }
}

fn atomic_save(path: &Path, data: &[u8], expected: Option<&[u8]>) -> Result<()> {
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

pub struct ManagedProcess(Option<Child>);

pub struct SharedHost {
    endpoint: url::Url,
    oauth_authority: url::Url,
    ngrok: PathBuf,
    gateway: ManagedProcess,
    tunnel: ManagedProcess,
}

impl SharedHost {
    pub fn start(endpoint: &str) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Settings {
            oauth_authority: String,
            ngrok_path: PathBuf,
        }

        let settings_path = rust_data().join("shared-host.json");
        let settings: Settings = serde_json::from_slice(
            &fs::read(&settings_path)
                .with_context(|| format!("Read {}", settings_path.display()))?,
        )
        .context("Read Shared Gateway host settings")?;
        let endpoint = crate::shared_auth::https_origin(endpoint)?;
        let oauth_authority = crate::shared_auth::https_origin(&settings.oauth_authority)?;
        ensure!(
            endpoint.path() == "/" && oauth_authority.path() == "/",
            "Shared Gateway and OAuth addresses must be HTTPS origins"
        );
        ensure!(
            settings.ngrok_path.is_absolute() && settings.ngrok_path.is_file(),
            "Set ngrokPath to the installed ngrok executable"
        );
        let mut host = Self {
            endpoint,
            oauth_authority,
            ngrok: settings.ngrok_path,
            gateway: ManagedProcess::empty(),
            tunnel: ManagedProcess::empty(),
        };
        host.keep_running()?;
        Ok(host)
    }

    pub fn keep_running(&mut self) -> Result<()> {
        const LISTEN: &str = "127.0.0.1:5230";
        if self.gateway.pid().is_none() {
            let mut command = Command::new(env::current_exe()?);
            command
                .arg("shared-server")
                .env("AGENTBRIDGE_SHARED_LISTEN", LISTEN)
                .env("Security__PublicBaseUrl", self.endpoint.as_str())
                .env("Security__OAuth__Authority", self.oauth_authority.as_str())
                .env(
                    "Security__OAuth__Audience",
                    self.endpoint.join("mcp")?.as_str(),
                )
                .env(
                    "SharedGateway__DeviceStorePath",
                    crate::shared_store::default_path(),
                );
            self.gateway.spawn(command, "shared-gateway.log")?;
        }
        if self.tunnel.pid().is_none() {
            let mut command = Command::new(&self.ngrok);
            command
                .args(["http", &format!("http://{LISTEN}")])
                .args(["--url", &self.endpoint.origin().ascii_serialization()])
                .args(["--inspect=false", "--log=stdout", "--log-level=warn"]);
            self.tunnel.spawn(command, "shared-ngrok.log")?;
        }
        Ok(())
    }
}

impl ManagedProcess {
    pub fn empty() -> Self {
        Self(None)
    }

    pub fn pid(&mut self) -> Option<u32> {
        let child = self.0.as_mut()?;
        if child.try_wait().ok()?.is_none() {
            return Some(child.id());
        }
        self.0 = None;
        None
    }

    pub fn start_rust(&mut self, endpoint: &str, config: &Path, desktop: bool) -> Result<u32> {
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
        ensure!(self.pid().is_none(), "Tiến trình do GUI quản lý đang chạy");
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

    fn spawn(&mut self, mut command: Command, log_name: &str) -> Result<u32> {
        ensure!(self.pid().is_none(), "Tiến trình do GUI quản lý đang chạy");
        let directory = rust_data().join("logs");
        fs::create_dir_all(&directory)?;
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(directory.join(log_name))?;
        let child = command
            .creation_flags(HIDDEN)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?;
        let pid = child.id();
        self.0 = Some(child);
        Ok(pid)
    }

    pub fn stop(&mut self) -> Result<()> {
        let Some(child) = &mut self.0 else {
            return Ok(());
        };
        if child.try_wait()?.is_none() {
            child.kill()?;
            child.wait()?;
        }
        self.0 = None;
        Ok(())
    }
}

impl Drop for ManagedProcess {
    fn drop(&mut self) {
        let _ = self.stop();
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
