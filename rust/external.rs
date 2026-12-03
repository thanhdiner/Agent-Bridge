use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use futures_util::future::join_all;
use process_wrap::tokio::{CommandWrap, CreationFlags, JobObject, KillOnDrop};
use rmcp::{
    ErrorData, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, ClientCapabilities, ClientConfig, Implementation,
        Tool, ToolAnnotations,
    },
    service::{RoleClient, RunningService, ServiceError},
    transport::TokioChildProcess,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{process::Command, sync::Mutex, time::timeout};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::{control_center, files::WorkspaceConfig};

const NPM_PRESETS: [(&str, &str); 8] = [
    ("chrome-devtools", "chrome-devtools-mcp@1.14.0"),
    ("context7", "@upstash/context7-mcp@4.9.1"),
    (
        "filesystem",
        "@modelcontextprotocol/server-filesystem@2.4.1",
    ),
    ("github-mcp", "@modelcontextprotocol/server-github@2025.4.8"),
    ("memory", "@modelcontextprotocol/server-memory@2.2.2"),
    ("playwright", "@playwright/mcp@0.0.86"),
    (
        "puppeteer",
        "@modelcontextprotocol/server-puppeteer@2025.5.12",
    ),
    (
        "sequential-thinking",
        "@modelcontextprotocol/server-sequential-thinking@2.2.0",
    ),
];
const UV_PRESETS: [(&str, &str); 2] = [
    ("fetch-mcp", "mcp-server-fetch==2026.11.27"),
    ("git-mcp", "mcp-server-git==2026.11.27"),
];

pub const MAX_SHARED_CATALOG_BYTES: usize = 1024 * 1024;
pub const MAX_SHARED_TOOLS: usize = 256;
pub const SHARED_COMMAND: &str = "ExternalMcpCommand";

pub fn is_shared_name(full_name: &str) -> bool {
    let Some((provider, tool)) = full_name.split_once('.') else {
        return false;
    };
    valid_provider_name(provider)
        && full_name.len() <= 128
        && !tool.is_empty()
        && tool
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

pub fn shared_schema_compatible(tool: &Tool) -> bool {
    is_shared_name(&tool.name)
        && tool.input_schema.get("type").and_then(Value::as_str) == Some("object")
        && tool.input_schema.get("properties").is_none_or(|value| {
            value
                .as_object()
                .is_some_and(|props| !props.contains_key("deviceId"))
        })
        && !tool
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().any(|item| item == "deviceId"))
}

pub fn shared_definition(mut tool: Tool) -> Tool {
    let schema = Arc::make_mut(&mut tool.input_schema);
    let properties = schema.entry("properties").or_insert_with(|| json!({}));
    properties
        .as_object_mut()
        .expect("validated tool properties")
        .insert(
            "deviceId".into(),
            json!({"type":"string","description":"Optional paired Windows device ID."}),
        );
    tool.icons = None;
    tool.meta = None;
    // Provider hints cannot establish that an action is safe on the paired device.
    tool.annotations = Some(ToolAnnotations::new().open_world(true));
    tool
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    pub enabled: BTreeSet<String>,
    pub servers: BTreeMap<String, Server>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Server {
    pub command: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inherit_env: Vec<String>,
    #[serde(default = "default_startup")]
    pub initialize_timeout_seconds: u64,
    #[serde(default = "default_call")]
    pub tool_call_timeout_seconds: u64,
}

const fn default_startup() -> u64 {
    40
}

const fn default_call() -> u64 {
    120
}

impl Config {
    pub fn names(&self) -> BTreeSet<String> {
        NPM_PRESETS
            .iter()
            .chain(&UV_PRESETS)
            .map(|(name, _)| (*name).to_owned())
            .chain(self.servers.keys().cloned())
            .chain(self.enabled.iter().cloned())
            .collect()
    }
}

fn valid_provider_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
}

pub(crate) fn executable(name: &Path) -> Option<PathBuf> {
    if name.is_absolute() {
        return (name
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            && name.is_file())
        .then(|| name.to_owned());
    }
    if name.components().count() != 1 {
        return None;
    }
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .flat_map(|directory| {
            let file = directory.join(name);
            let exe = file.with_extension("exe");
            [file, exe]
        })
        .find(|file| {
            file.is_file()
                && file
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        })
}

struct Settings {
    server: Server,
    npm: Option<&'static str>,
}

fn preset(name: &str, workspaces: &[WorkspaceConfig]) -> Result<Settings> {
    let (command, mut args, npm) =
        if let Some((_, package)) = NPM_PRESETS.iter().find(|(id, _)| *id == name) {
            (
                executable(&control_center::rust_data().join("external-mcp/runtime/node/node.exe"))
                    .or_else(|| executable(Path::new("node.exe")))
                    .context("Cần Node.js trong PATH hoặc thư mục runtime của AgentBridge")?,
                Vec::new(),
                Some(*package),
            )
        } else if let Some((_, package)) = UV_PRESETS.iter().find(|(id, _)| *id == name) {
            (
                executable(Path::new("uvx.exe")).context("Cần uvx trong PATH")?,
                vec![(*package).into()],
                None,
            )
        } else {
            return Err(anyhow!("Provider chưa được khai báo"));
        };
    let mut inherit_env = Vec::new();
    let mut working_directory = None;
    match name {
        "chrome-devtools" => args.push("--autoConnect".into()),
        "filesystem" => {
            let roots: Vec<_> = workspaces
                .iter()
                .filter(|workspace| workspace.writable)
                .collect();
            ensure!(
                !roots.is_empty(),
                "Cần ít nhất một workspace cho phép ghi để bật filesystem"
            );
            for workspace in roots {
                args.push(
                    workspace
                        .path
                        .to_str()
                        .context("Đường dẫn workspace không dùng được")?
                        .to_owned(),
                );
            }
        }
        "github-mcp" => inherit_env.push("GITHUB_PERSONAL_ACCESS_TOKEN".into()),
        "context7" => inherit_env.push("CONTEXT7_API_KEY".into()),
        "memory" => {
            let directory = control_center::rust_data()
                .join("external-mcp")
                .join("memory");
            std::fs::create_dir_all(&directory).context("Không tạo được thư mục Memory")?;
            working_directory = Some(directory);
        }
        _ => {}
    }
    Ok(Settings {
        npm,
        server: Server {
            command,
            args,
            working_directory,
            inherit_env,
            initialize_timeout_seconds: if name == "puppeteer" { 180 } else { 90 },
            tool_call_timeout_seconds: default_call(),
        },
    })
}

impl Server {
    fn command(&self) -> Result<Command> {
        let command =
            executable(&self.command).context("Không tìm thấy chương trình provider (.exe)")?;
        let mut command = Command::new(command);
        command.env_clear();
        // Child packages need the normal Windows profile and executable search path.
        // Provider credentials only enter the child via an explicit inheritEnv entry.
        for key in [
            "PATH",
            "PATHEXT",
            "SystemRoot",
            "SystemDrive",
            "ComSpec",
            "TEMP",
            "TMP",
            "USERPROFILE",
            "USERNAME",
            "HOMEDRIVE",
            "HOMEPATH",
            "APPDATA",
            "LOCALAPPDATA",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
            "ALLUSERSPROFILE",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "NO_PROXY",
            "SSL_CERT_FILE",
            "NODE_EXTRA_CA_CERTS",
        ] {
            if let Some(value) = env::var_os(key) {
                command.env(key, value);
            }
        }
        if let Some(directory) = &self.working_directory {
            ensure!(
                directory.is_absolute() && directory.is_dir(),
                "Thư mục provider phải là đường dẫn tuyệt đối có sẵn"
            );
            command.current_dir(directory);
        }
        if self
            .command
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("node.exe"))
            && let Some(directory) = self
                .command
                .parent()
                .filter(|directory| directory.is_absolute())
        {
            let path = env::var_os("PATH").unwrap_or_default();
            let paths = std::iter::once(directory.to_owned()).chain(env::split_paths(&path));
            command.env(
                "PATH",
                env::join_paths(paths).context("Không tạo được PATH cho Node.js")?,
            );
        }
        Ok(command)
    }
}

pub(crate) fn managed_command(command: Command) -> CommandWrap {
    let mut wrapped = CommandWrap::from(command);
    wrapped
        .wrap(CreationFlags(CREATE_NO_WINDOW))
        .wrap(KillOnDrop)
        .wrap(JobObject);
    wrapped
}

impl Settings {
    async fn launch(&self, name: &str) -> Result<TokioChildProcess> {
        let mut command = self.server.command()?;
        if let Some(package) = self.npm {
            if name == "filesystem" {
                let mut probe = self.server.command()?;
                probe.args(["-e", "process.exit(typeof require('node:util').getSystemErrorMessage === 'function' ? 0 : 1)"])
                    .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
                let mut child = managed_command(probe)
                    .spawn()
                    .context("Không kiểm tra được phiên bản Node.js")?;
                ensure!(
                    child.wait().await?.success(),
                    "Filesystem cần Node.js 22.12 trở lên (LTS)"
                );
            }
            command.arg(install_npm(name, package, &self.server).await?);
        }
        command.args(&self.server.args);
        for key in &self.server.inherit_env {
            if !key.is_empty()
                && !key.contains(['=', '\0'])
                && let Some(value) = env::var_os(key)
            {
                command.env(key, value);
            }
        }
        let (transport, _) = TokioChildProcess::builder(managed_command(command))
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| anyhow!("Không khởi chạy được provider: {error}"))?;
        Ok(transport)
    }
}

async fn install_npm(name: &str, spec: &str, server: &Server) -> Result<PathBuf> {
    let (package, version) = spec
        .rsplit_once('@')
        .context("Cần phiên bản gói npm cố định")?;
    let packages = control_center::rust_data()
        .join("external-mcp")
        .join("packages");
    let installed = packages.join(format!("{name}-{version}"));
    if installed.is_dir() {
        return npm_entry(&installed, package);
    }

    let npm = server
        .command
        .with_file_name("node_modules")
        .join("npm/bin/npm-cli.js");
    ensure!(npm.is_file(), "Cần npm đi kèm Node.js để cài provider");
    std::fs::create_dir_all(&packages).context("Không tạo được thư mục gói provider")?;
    let staged = tempfile::Builder::new()
        .prefix("stage-")
        .tempdir_in(&packages)?;
    let mut install = server.command()?;
    install
        .arg(npm)
        .arg("install")
        .arg("--prefix")
        .arg(staged.path())
        .args([
            "--no-save",
            "--no-package-lock",
            "--no-fund",
            "--no-audit",
            "--prefer-offline",
            "--",
            spec,
        ])
        .current_dir(staged.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut installer = managed_command(install)
        .spawn()
        .context("Không chạy được npm")?;
    let status = installer
        .wait()
        .await
        .context("Không đọc được kết quả cài npm")?;
    ensure!(status.success(), "npm chưa cài được {spec} ({status})");
    npm_entry(staged.path(), package)?;

    // Publish only a completed install. Parallel clients can reuse the first one published.
    if let Err(error) = std::fs::rename(staged.path(), &installed)
        && !installed.is_dir()
    {
        return Err(error).context("Không lưu được gói npm đã cài");
    }
    npm_entry(&installed, package)
}

fn npm_entry(root: &Path, package: &str) -> Result<PathBuf> {
    let module = root.join("node_modules").join(package);
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(module.join("package.json")).context("Thiếu manifest của gói npm")?,
    )
    .context("Manifest của gói npm không hợp lệ")?;
    let package_name = package.rsplit('/').next().unwrap_or(package);
    let entry = manifest["bin"]
        .as_str()
        .or_else(|| {
            let bins = manifest["bin"].as_object()?;
            bins.get(package_name)
                .or_else(|| (bins.len() == 1).then(|| bins.values().next()).flatten())?
                .as_str()
        })
        .context("Gói npm chưa khai báo lệnh provider")?;
    let entry = Path::new(entry);
    ensure!(
        !entry.as_os_str().is_empty()
            && entry
                .components()
                .all(|part| matches!(part, Component::CurDir | Component::Normal(_))),
        "Đường dẫn lệnh npm không hợp lệ"
    );
    let entry = module.join(entry);
    ensure!(entry.is_file(), "Gói npm thiếu tệp lệnh provider");
    Ok(entry)
}

pub struct Catalog {
    pub provider: String,
    pub tools: Vec<Tool>,
    pub error: Option<String>,
}

pub struct Host {
    providers: BTreeMap<String, Provider>,
}

struct Provider {
    name: String,
    settings: Result<Settings, String>,
    state: Mutex<State>,
}

#[derive(Default)]
enum State {
    #[default]
    Empty,
    Ready(Arc<Session>),
    Failed {
        error: String,
        retry_at: Instant,
    },
}

struct Session {
    client: RunningService<RoleClient, ClientConfig>,
    tools: Vec<Tool>,
}

impl Host {
    pub fn new(config: &Config, workspaces: &[WorkspaceConfig]) -> Self {
        let providers = config
            .enabled
            .iter()
            .map(|name| {
                let settings = if !valid_provider_name(name) {
                    Err("Tên provider phải dùng chữ thường, số, '-' hoặc '_'".into())
                } else if let Some(server) = config.servers.get(name) {
                    Ok(Settings {
                        server: server.clone(),
                        npm: None,
                    })
                } else {
                    preset(name, workspaces).map_err(|error| error.to_string())
                };
                (
                    name.clone(),
                    Provider {
                        name: name.clone(),
                        settings,
                        state: Mutex::default(),
                    },
                )
            })
            .collect();
        Self { providers }
    }

    pub async fn catalogs(&self) -> Vec<Catalog> {
        join_all(self.providers.values().map(|provider| async {
            let (tools, error) = match provider.connect().await {
                Ok(session) => (session.tools.clone(), None),
                Err(error) => (Vec::new(), Some(error)),
            };
            Catalog {
                provider: provider.name.clone(),
                tools,
                error,
            }
        }))
        .await
    }

    pub async fn call(
        &self,
        mut request: CallToolRequestParams,
    ) -> Result<CallToolResponse, ErrorData> {
        let (name, tool_name) = request
            .name
            .split_once('.')
            .ok_or_else(|| ErrorData::invalid_params("Unknown AgentBridge tool", None))?;
        let provider = self.providers.get(name).ok_or_else(|| {
            ErrorData::invalid_params("Unknown or disabled external provider", None)
        })?;
        let session = provider
            .connect()
            .await
            .map_err(|error| provider.unavailable(error))?;
        if !session.tools.iter().any(|tool| tool.name == request.name) {
            return Err(ErrorData::invalid_params(
                "External provider does not advertise this tool",
                None,
            ));
        }
        request.name = tool_name.to_owned().into();
        provider.call(&session, request).await
    }
}

impl Provider {
    async fn connect(&self) -> Result<Arc<Session>, String> {
        let settings = self.settings.as_ref().map_err(Clone::clone)?;
        let mut state = self.state.lock().await;
        match &*state {
            State::Ready(session) if !session.client.is_closed() => return Ok(session.clone()),
            State::Failed { error, retry_at } if *retry_at > Instant::now() => {
                return Err(error.clone());
            }
            _ => {}
        }
        *state = State::Empty;
        match self.start(settings).await {
            Ok(session) => {
                let session = Arc::new(session);
                *state = State::Ready(session.clone());
                Ok(session)
            }
            Err(error) => {
                let error = error.to_string();
                *state = State::Failed {
                    error: error.clone(),
                    retry_at: Instant::now() + Duration::from_secs(15),
                };
                Err(error)
            }
        }
    }

    async fn start(&self, settings: &Settings) -> Result<Session> {
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("AgentBridge Rust", env!("CARGO_PKG_VERSION")),
        );
        let max_time =
            Duration::from_secs(settings.server.initialize_timeout_seconds.clamp(1, 180));
        let (client, tools) = timeout(max_time, async {
            let transport = settings.launch(&self.name).await?;
            let client = client
                .serve(transport)
                .await
                .context("Provider không bắt tay được MCP")?;
            let tools = client
                .peer()
                .list_all_tools_with_max_pages(32)
                .await
                .context("Provider không trả về danh mục công cụ")?;
            Ok::<_, anyhow::Error>((client, tools.items))
        })
        .await
        .context("Hết thời gian đọc danh mục provider")??;
        let mut seen = BTreeSet::new();
        let tools = tools
            .into_iter()
            .filter_map(|mut tool| {
                let name = format!("{}.{}", self.name, tool.name);
                if tool.name.is_empty()
                    || name.len() > 128
                    || !name.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
                    })
                    || !seen.insert(name.clone())
                {
                    return None;
                }
                tool.name = name.into();
                Some(tool)
            })
            .collect();
        Ok(Session { client, tools })
    }

    async fn call(
        &self,
        session: &Arc<Session>,
        request: CallToolRequestParams,
    ) -> Result<CallToolResponse, ErrorData> {
        let settings = self
            .settings
            .as_ref()
            .map_err(|error| self.unavailable(error))?;
        let max_time = Duration::from_secs(settings.server.tool_call_timeout_seconds.clamp(1, 900));
        match timeout(max_time, session.client.peer().call_tool_once(request)).await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(ServiceError::McpError(error))) => Err(error),
            Ok(Err(_)) => {
                let mut state = self.state.lock().await;
                if matches!(&*state, State::Ready(current) if Arc::ptr_eq(current, session)) {
                    *state = State::Empty;
                }
                Err(self.unavailable("Mất kết nối với provider khi gọi tool"))
            }
            Err(_) => Err(self.unavailable("Hết thời gian gọi tool")),
        }
    }

    fn unavailable(&self, error: impl std::fmt::Display) -> ErrorData {
        ErrorData::internal_error(format!("External provider '{}': {error}", self.name), None)
    }
}
