use std::{
    env, fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use zeroize::{Zeroize, Zeroizing};

use crate::{control_center as data, shared_auth, shared_profile};

#[path = "setup_pin.rs"]
pub(crate) mod local_pin;
pub(crate) use local_pin::{LOCAL_OWNER, approved_redirect, google_redirect};
#[path = "setup_provider.rs"]
mod provider;
#[path = "setup_tunnel.rs"]
mod tunnel;
#[path = "setup_window.rs"]
mod window;
pub use window::{launch, launch_pairing, run};

pub const SAMPLE_FILE: &str = "hello.txt";
pub const SAMPLE_CONTENT: &str = "AgentBridge read-only setup OK";
const NGROK_CONFIG: &[u8] = b"version: 3\nagent:\n  web_addr: false\n";

pub const FULL_SCOPES: &[&str] = &["devices:pair", "files:read", "files:write", "dev:execute"];
pub const FULL_ACCESS_FILE: &str = "full-access-device";

pub fn access_path() -> PathBuf {
    file(FULL_ACCESS_FILE)
}

pub fn full_access_device(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut id = String::new();
    fs::File::open(path)
        .ok()?
        .take(41)
        .read_to_string(&mut id)
        .ok()?;
    crate::shared::device_id_valid(&id).then_some(id)
}

fn configure_access(enable: bool) -> Result<()> {
    let host = load_host()?.context("Chưa có Gateway của wizard.")?;
    let profile =
        shared_profile::Profile::load()?.context("Ghép máy trước khi bật Full Access.")?;
    ensure!(
        profile.setup_workspace.is_some() && profile.matches(&host.origin()?),
        "Pairing không thuộc Gateway của wizard."
    );
    let path = access_path();
    let before = data::optional_file(&path)?;
    if enable {
        data::atomic_save(&path, profile.device_id.as_bytes(), before.as_deref())
    } else if before.is_some() {
        fs::remove_file(path).context("Tắt Full Access")
    } else {
        Ok(())
    }
}

pub fn permits_sample(command: &str, path: Option<&str>) -> bool {
    command == "ReadFileCommand" && path == Some(SAMPLE_FILE)
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostSettings {
    pub public_origin: String,
    pub issuer: String,
    pub ngrok: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_device: Option<String>,
    encrypted_token: String,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Draft {
    pub public_origin: String,
    pub issuer: String,
    pub ngrok: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verified_tunnel_token: Option<String>,
}

fn file(name: &str) -> PathBuf {
    data::rust_data().join("setup").join(name)
}

pub fn origin(input: &str) -> Result<Url> {
    let url = shared_auth::https_origin(input.trim()).map_err(|_| {
        anyhow::anyhow!("Enter an HTTPS origin without credentials, query or fragment.")
    })?;
    ensure!(
        url.path() == "/",
        "Nhập URL gốc HTTPS, ví dụ https://ten.ngrok-free.dev. Wizard thêm /mcp khi sao chép."
    );
    ensure!(
        matches!(url.host(), Some(url::Host::Domain(host)) if host.contains('.') && !host.ends_with(".localhost")),
        "Enter a public DNS hostname."
    );
    Ok(url)
}

impl HostSettings {
    pub fn origin(&self) -> Result<Url> {
        origin(&self.public_origin)
    }

    pub fn authtoken(&self) -> Result<Zeroizing<String>> {
        decrypt_authtoken(&self.encrypted_token)
    }
}

fn decrypt_authtoken(encrypted: &str) -> Result<Zeroizing<String>> {
    let encrypted = STANDARD
        .decode(encrypted)
        .context("Read stored tunnel credential")?;
    let mut clear = shared_profile::dpapi(encrypted, false)?;
    let token = String::from_utf8(std::mem::take(&mut *clear)).map_err(|error| {
        // This should only be possible for corrupt data protected by this Windows user.
        let mut bytes = error.into_bytes();
        bytes.zeroize();
        anyhow::anyhow!("Stored tunnel credential is invalid")
    })?;
    Ok(Zeroizing::new(token))
}

pub fn load_host() -> Result<Option<HostSettings>> {
    local_pin::host_at(&data::rust_data())
}

fn save_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let before = data::optional_file(path)?;
    data::atomic_save(path, &serde_json::to_vec_pretty(value)?, before.as_deref())
}

fn load_draft() -> Result<Draft> {
    if let Some(contents) = data::optional_file(&file("draft.json"))? {
        return serde_json::from_slice(&contents).context("Read setup draft");
    }
    if let Some(host) = load_host()? {
        return Ok(Draft {
            public_origin: host.public_origin,
            issuer: host.issuer,
            ngrok: host.ngrok,
            verified_tunnel_token: None,
        });
    }
    Ok(Draft::default())
}

fn clean_draft(draft: &Draft) -> Result<Draft> {
    Ok(Draft {
        public_origin: if draft.public_origin.is_empty() {
            String::new()
        } else {
            origin(&draft.public_origin)?.to_string()
        },
        issuer: if draft.issuer.is_empty() {
            String::new()
        } else {
            auth0_issuer(&draft.issuer)?.to_string()
        },
        ngrok: draft.ngrok.clone(),
        verified_tunnel_token: draft.verified_tunnel_token.clone(),
    })
}

fn save_draft(draft: &Draft) -> Result<()> {
    let mut clean = clean_draft(draft)?;
    clean.verified_tunnel_token = load_draft()?.verified_token_for(&clean);
    save_json(&file("draft.json"), &clean)
}

impl Draft {
    fn verified_token_for(&self, other: &Draft) -> Option<String> {
        (self.public_origin == other.public_origin && self.ngrok == other.ngrok)
            .then(|| self.verified_tunnel_token.clone())
            .flatten()
    }

    fn resume_page(&self, hosted: bool, paired: bool) -> usize {
        if hosted {
            if paired { 4 } else { 2 }
        } else if self.verified_tunnel_token.is_some() {
            1
        } else {
            0
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ClientSetup {
    issuer: String,
    audience: String,
    callback: String,
    client_id: String,
}

impl ClientSetup {
    fn matches(&self, issuer: &Url, audience: &Url) -> bool {
        self.issuer == issuer.as_str() && self.audience == audience.as_str()
    }
}

fn load_client_setup(host: Option<&HostSettings>) -> Result<ClientSetup> {
    let Some(host) = host else {
        return Ok(ClientSetup::default());
    };
    let Some(bytes) = data::optional_file(&file("oauth-client.json"))? else {
        return Ok(ClientSetup::default());
    };
    let state: ClientSetup =
        serde_json::from_slice(&bytes).context("Đọc thông tin OAuth client đã lưu")?;
    let audience = host.origin()?.join("mcp")?;
    if state.matches(&auth0_issuer(&host.issuer)?, &audience) {
        if !state.callback.is_empty() {
            provider::chatgpt_callback(&state.callback)?;
        }
        if !state.client_id.is_empty() {
            provider::valid_client_id(&state.client_id)?;
        }
        return Ok(state);
    }
    Ok(ClientSetup::default())
}

fn save_client_setup(state: &ClientSetup) -> Result<()> {
    save_json(&file("oauth-client.json"), state)
}

fn auth0_issuer(input: &str) -> Result<Url> {
    let input = input.trim();
    if !input.contains("://") && !input.contains('/') && !input.is_empty() {
        origin(&format!("https://{input}"))
    } else {
        origin(input)
    }
}

fn encrypt_authtoken(token: &str) -> Result<String> {
    let token = token.trim();
    ensure!(
        (12..=1024).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_graphic()),
        "Dán agent authtoken từ Your Authtoken của ngrok."
    );
    Ok(STANDARD.encode(&*shared_profile::dpapi(token.as_bytes().to_vec(), true)?))
}

async fn prepare_tunnel(mut draft: Draft, supplied: Zeroizing<String>) -> Result<Draft> {
    let mut saved = load_draft()?;
    let selected = if draft.public_origin.trim().is_empty() {
        None
    } else {
        Some(origin(&draft.public_origin)?)
    };
    draft.public_origin = selected.as_ref().map_or("", Url::as_str).to_owned();
    let token = if supplied.trim().is_empty() {
        if let Some(encrypted) = saved.verified_token_for(&draft) {
            decrypt_authtoken(&encrypted)?
        } else {
            load_host()?
                .context("Dán agent authtoken từ Your Authtoken của ngrok trước khi tìm domain.")?
                .authtoken()?
        }
    } else {
        supplied
    };
    let encrypted = encrypt_authtoken(&token)?;
    draft.ngrok = if draft.ngrok.as_os_str().is_empty() {
        match find_ngrok() {
            Some(path) => path,
            None => install_ngrok().await?.context(
                "Đã chạy WinGet. Nếu chưa thấy ngrok.exe, chọn tệp từ bản tải chính thức.",
            )?,
        }
    } else {
        validate_ngrok(&draft.ngrok)?
    };
    let found = tunnel::discover(&draft.ngrok, token.trim(), selected.as_ref()).await?;
    saved.public_origin = found.to_string();
    saved.ngrok = draft.ngrok;
    saved.verified_tunnel_token = Some(encrypted);
    save_json(&file("draft.json"), &saved)?;
    Ok(saved)
}

pub fn ngrok_config() -> Result<PathBuf> {
    let config = file("ngrok.yml");
    let before = data::optional_file(&config)?;
    match before {
        None => data::atomic_save(&config, NGROK_CONFIG, None)?,
        Some(bytes) => ensure!(
            bytes == NGROK_CONFIG,
            "Managed ngrok config differs from the setup template"
        ),
    }
    Ok(config)
}

fn validate_ngrok(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("ngrok.exe"))
            && path.is_file(),
        "Locate ngrok.exe or install it using the official Windows package."
    );
    // Keep WinGet's link path when it is valid. Its resolution can change on a WinGet update.
    Ok(path.to_owned())
}

fn find_ngrok() -> Option<PathBuf> {
    let local = env::var_os("LOCALAPPDATA").map(PathBuf::from);
    local
        .into_iter()
        .flat_map(|dir| {
            [
                dir.join("Microsoft/WinGet/Links/ngrok.exe"),
                dir.join("Microsoft/WindowsApps/ngrok.exe"),
            ]
        })
        .chain(
            env::var_os("PATH")
                .into_iter()
                .flat_map(|paths| env::split_paths(&paths).collect::<Vec<_>>())
                .map(|dir| dir.join("ngrok.exe")),
        )
        .find_map(|path| validate_ngrok(&path).ok())
}

async fn install_ngrok() -> Result<Option<PathBuf>> {
    let path = PathBuf::from(
        env::var_os("LOCALAPPDATA").context("Windows user data directory unavailable")?,
    )
    .join("Microsoft/WindowsApps/winget.exe");
    ensure!(
        path.is_file(),
        "WinGet is unavailable. Use the official ngrok download and browse to ngrok.exe."
    );
    let mut cmd = tokio::process::Command::new(path);
    cmd.args([
        "install",
        "--id",
        "9MVS1J51GMK6",
        "--exact",
        "--source",
        "msstore",
        "--disable-interactivity",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .creation_flags(CREATE_NO_WINDOW.0)
    .kill_on_drop(true);
    let result = tokio::time::timeout(Duration::from_secs(120), cmd.status())
        .await
        .context("WinGet timed out. Check Installed apps before retrying.")?
        .context("Could not start WinGet")?;
    let found = find_ngrok();
    ensure!(
        result.success() || found.is_some(),
        "WinGet did not install ngrok. If agreements, permissions or WinGet are unavailable, use the official download."
    );
    Ok(found)
}

async fn save_host(draft: Draft, token: Zeroizing<String>) -> Result<HostSettings> {
    let public = origin(&draft.public_origin)?;
    let issuer = auth0_issuer(&draft.issuer)?;
    let ngrok = validate_ngrok(&draft.ngrok)?;
    let old = load_host()?;
    ensure!(old.as_ref().is_none_or(|h| h.pin_device.is_none()), "PIN host already exists");
    // A wizard-managed store never takes over an existing installation.
    ensure!(
        !data::rust_data().join("shared-host.json").exists(),
        "This Windows user already has a legacy self-host configuration. Use a separate Windows user for fresh setup."
    );
    if let Some(profile) = shared_profile::Profile::load()? {
        ensure!(
            profile.setup_workspace.is_some() && profile.matches(&public),
            "This Windows user has an existing pairing. Setup will not replace it."
        );
    }
    let changing_origin = old.as_ref().is_some_and(|saved| {
        saved.issuer != issuer.as_str() || saved.public_origin != public.as_str()
    });
    let supplied = token.trim();
    let encrypted_token = if supplied.is_empty() {
        load_draft()?
            .verified_token_for(&clean_draft(&draft)?)
            .or_else(|| old.as_ref().map(|host| host.encrypted_token.clone()))
            .context("Chạy bước tìm URL ngrok hoặc nhập agent authtoken trước khi tiếp tục.")?
    } else {
        encrypt_authtoken(supplied)?
    };
    shared_auth::Auth::for_setup(issuer.as_str(), public.join("mcp")?.as_str())
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Kiểm tra Auth0 thất bại. Đối chiếu issuer, HTTPS, JWKS và PKCE S256. ({error})"
            )
        })?;
    // Keep the supervisor stopped until the new origin is committed.
    let _stopped_supervisor = if changing_origin {
        let lock = crate::lifecycle::try_lock(&data::rust_data().join("instance-locks/control-center.lock"))?
            .context("Exit the AgentBridge tray first, then use Save and start again to correct the origin or issuer.")?;
        ensure!(
            shared_profile::Profile::load()?.is_none() && !file("devices.json").exists(),
            "A paired Gateway requires a separate migration to change its origin or issuer."
        );
        Some(lock)
    } else {
        None
    };
    let host = HostSettings {
        pin_device: None,
        public_origin: public.to_string(),
        issuer: issuer.to_string(),
        ngrok,
        encrypted_token,
    };
    ngrok_config()?;
    save_json(&file("host.json"), &host)?;
    Ok(host)
}

fn start_host(host: &HostSettings) -> Result<()> {
    Command::new(env::current_exe()?)
        .args([
            "gui",
            "--hidden",
            "--host-shared",
            "--gateway-url",
            &host.public_origin,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .context("Start the AgentBridge supervisor")?;
    Ok(())
}

async fn public_ready(host: &HostSettings) -> Result<()> {
    let base = host.origin()?;
    let http = crate::compat::http_client(&base)?;
    let request = |path| -> Result<reqwest::RequestBuilder> {
        Ok(http
            .get(base.join(path)?)
            .header("ngrok-skip-browser-warning", "1")
            .timeout(Duration::from_secs(5)))
    };
    let response = request("healthz")?
        .send()
        .await
        .context("Public HTTPS health check failed")?;
    if response
        .headers()
        .get("ngrok-error-code")
        .is_some_and(|code| code == "ERR_NGROK_3200")
    {
        anyhow::bail!("Ngrok endpoint offline. Check the assigned domain and agent authtoken.");
    }
    let health: Value = response
        .error_for_status()
        .context("Unexpected public health status")?
        .json()
        .await
        .context("Ngrok did not return AgentBridge health JSON")?;
    ensure!(
        health["status"] == "ok" && health["mode"] == "shared" && health["runtime"] == "rust",
        "Incorrect public Gateway health response."
    );
    let pin = host.pin_device.is_some();
    let endpoint = if pin { "pin/mcp" } else { "mcp" };
    let metadata_path = if pin { ".well-known/oauth-protected-resource/pin/mcp" }
                        else { ".well-known/oauth-protected-resource/mcp" };
    let metadata_url = base.join(metadata_path)?;
    let metadata: Value = request(metadata_path)?
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    if pin {
        let discovery: Value = request(".well-known/oauth-authorization-server")?
            .send().await?.error_for_status()?.json().await?;
        let issuer = base.origin().ascii_serialization();
        ensure!(metadata["resource"] == base.join(endpoint)?.as_str()
            && metadata["authorization_servers"] == serde_json::json!([issuer])
            && discovery["issuer"] == issuer
            && discovery["code_challenge_methods_supported"] == serde_json::json!(["S256"])
            && discovery["token_endpoint"] == base.join("pin/token")?.as_str(),
            "PIN OAuth discovery mismatch");
    } else {
    ensure!(
        metadata["resource"] == base.join("mcp")?.as_str()
            && metadata["authorization_servers"] == serde_json::json!([host.issuer])
            && metadata["scopes_supported"] == serde_json::json!(FULL_SCOPES),
        "OAuth metadata chưa khớp. Khởi động lại AgentBridge nếu đang chạy bản cũ."
    );
    }
    let response = request(endpoint)?
        .header("accept", "application/json, text/event-stream")
        .send()
        .await?;
    ensure!(
        response.status() == reqwest::StatusCode::UNAUTHORIZED
            && response
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|value| oauth_challenge_matches(value, &metadata_url)),
        "Endpoint MCP phải trả 401 và WWW-Authenticate trỏ đúng đến metadata OAuth."
    );
    use tokio_tungstenite::tungstenite::Error;
    let mut websocket = base.join("hubs/agent?deviceId=setup-probe")?;
    websocket
        .set_scheme("wss")
        .map_err(|_| anyhow::anyhow!("Invalid WebSocket scheme"))?;
    let reply = tokio::time::timeout(
        Duration::from_secs(6),
        tokio_tungstenite::connect_async(websocket.as_str()),
    )
    .await?;
    let Err(Error::Http(rejected)) = reply else {
        anyhow::bail!("WebSocket ingress did not reach the authenticated AgentBridge route");
    };
    ensure!(
        rejected.status().as_u16() == 401
            && rejected
                .headers()
                .get("agentbridge-agent-route")
                .is_some_and(|v| v == "1"),
        "WebSocket ingress did not reach the authenticated AgentBridge route."
    );
    Ok(())
}

pub(crate) fn oauth_challenge_matches(value: &str, metadata_url: &Url) -> bool {
    let Some(params) = value.strip_prefix("Bearer ") else {
        return false;
    };
    let expected = format!("resource_metadata=\"{metadata_url}\"");
    let mut metadata = params
        .split(',')
        .map(str::trim)
        .filter(|param| param.starts_with("resource_metadata="));
    metadata.next() == Some(expected.as_str()) && metadata.next().is_none()
}

fn sample_workspace() -> Result<PathBuf> {
    let profile = PathBuf::from(
        env::var_os("USERPROFILE").context("Windows profile directory is unavailable")?,
    );
    // Keep the sample out of AppData, which the file tools deliberately reject.
    sample_workspace_in(&profile)
}

fn sample_workspace_in(profile: &Path) -> Result<PathBuf> {
    use std::io::Write;
    let folder = profile.join(format!(
        "AgentBridge-Sample-{}",
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir(&folder).context("Create the isolated read-only sample folder")?;
    let mut sample = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(folder.join(SAMPLE_FILE))?;
    sample.write_all(SAMPLE_CONTENT.as_bytes())?;
    Ok(folder)
}

pub fn record_smoke(device: &str) -> Result<()> {
    ensure!(
        crate::shared::device_id_valid(device),
        "Invalid setup device"
    );
    let marker = file("smoke-device");
    let before = data::optional_file(&marker)?;
    if before.as_deref() != Some(device.as_bytes()) {
        data::atomic_save(&marker, device.as_bytes(), before.as_deref())?;
    }
    Ok(())
}

fn smoke_verified(device: &str) -> Result<bool> {
    Ok(data::optional_file(&file("smoke-device"))?.as_deref() == Some(device.as_bytes()))
}

async fn device_status(host: &HostSettings) -> Result<SetupStatus> {
    public_ready(host).await?;
    let Some(profile) = shared_profile::Profile::load()? else {
        return Ok(SetupStatus::PublicReady);
    };
    let base = host.origin()?;
    ensure!(
        (profile.setup_workspace.is_some() || host.pin_device.as_ref() == Some(&profile.device_id)) && profile.matches(&base),
        "This pairing is not owned by this setup."
    );
    let online = profile
        .online(&crate::compat::http_client(&base)?, &base)
        .await?;
    if !online {
        return Ok(SetupStatus::Paired);
    }
    if host.pin_device.is_some() { return Ok(SetupStatus::PinOnline) }
    if full_access_device(&access_path()).as_deref() == Some(&profile.device_id) {
        return Ok(SetupStatus::FullAccess);
    }
    if smoke_verified(&profile.device_id)? {
        return Ok(SetupStatus::Verified);
    }
    Ok(SetupStatus::Online)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SetupStatus {
    PinOnline,
    PublicReady,
    Paired,
    Online,
    Verified,
    FullAccess,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_from_blank_legacy_and_verified_drafts_without_plaintext() -> Result<()> {
        let draft = Draft::default();
        assert_eq!(draft.resume_page(false, false), 0);
        assert!(draft.public_origin.is_empty() && draft.ngrok.as_os_str().is_empty());
        let mut legacy: Draft = serde_json::from_str(
            r#"{"publicOrigin":"https://account.ngrok-free.dev/","issuer":"","ngrok":"C:/Tools/ngrok.exe"}"#,
        )?;
        assert_eq!(legacy.resume_page(false, false), 0);
        let token = "fixture-tunnel-authtoken";
        legacy.verified_tunnel_token = Some(encrypt_authtoken(token)?);
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("draft.json");
        save_json(&path, &legacy)?;
        let contents = fs::read_to_string(&path)?;
        assert!(!contents.contains(token));
        let resumed: Draft = serde_json::from_str(&contents)?;
        assert_eq!(resumed.resume_page(false, false), 1);
        assert_eq!(resumed.resume_page(true, false), 2);
        assert_eq!(resumed.resume_page(true, true), 4);
        assert_eq!(
            decrypt_authtoken(&resumed.verified_token_for(&legacy).unwrap())?.as_str(),
            token
        );
        legacy.public_origin = "https://other.ngrok-free.dev/".into();
        assert!(resumed.verified_token_for(&legacy).is_none());
        Ok(())
    }

    #[test]
    fn setup_endpoints_accept_public_https_origins_only() {
        assert_eq!(
            origin("  https://unit.ngrok-free.dev  ").unwrap().as_str(),
            "https://unit.ngrok-free.dev/"
        );
        for invalid in [
            "https://user@unit.test",
            "https://unit.test/mcp",
            "https://unit.test/?secret=x",
            "https://unit.test/#x",
            "http://unit.test",
            "https://127.0.0.1",
            "https://localhost",
        ] {
            assert!(origin(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn setup_tunnel_token_round_trips_through_current_user_dpapi() -> Result<()> {
        let token = "fixture-not-a-real-token";
        let encrypted = STANDARD.encode(&*shared_profile::dpapi(token.as_bytes().to_vec(), true)?);
        let host = HostSettings {
        pin_device: None,
            public_origin: "https://public.test/".into(),
            issuer: "https://issuer.test/".into(),
            ngrok: PathBuf::new(),
            encrypted_token: encrypted,
        };
        assert!(!serde_json::to_string(&host)?.contains(token));
        assert_eq!(host.authtoken()?.as_str(), token);
        Ok(())
    }

    #[tokio::test]
    async fn setup_sample_uses_real_read_only_workspace() -> Result<()> {
        use crate::{
            files::Workspaces,
            tools::{Agent, TOOLS},
        };
        let temp = tempfile::tempdir_in(env::current_dir()?)?;
        let folder = sample_workspace_in(temp.path())?;
        let mut agent = Agent::new(Workspaces::new(Vec::new())?, true);
        agent.use_setup_workspace(folder.clone())?;
        assert!(!agent.desktop);
        let agent = std::sync::Arc::new(agent);
        let read = TOOLS.iter().find(|tool| tool.name == "fs_read").unwrap();
        let write = TOOLS.iter().find(|tool| tool.name == "fs_write").unwrap();
        let result = agent
            .execute(read, serde_json::json!({"path":SAMPLE_FILE}))
            .await
            .unwrap();
        assert_eq!(result["content"], SAMPLE_CONTENT);
        assert!(
            agent
                .execute(
                    read,
                    serde_json::json!({"path":temp.path().join(SAMPLE_FILE)})
                )
                .await
                .is_err()
        );
        let result = agent
            .execute(
                write,
                serde_json::json!({
                    "path":"unexpected.txt","content":"test","createIfMissing":true
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(result.code(), "WRITE_NOT_ALLOWED");
        assert!(!folder.join("unexpected.txt").exists());
        Ok(())
    }
}
