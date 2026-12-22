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
        JsonObject, Tool, ToolAnnotations,
    },
    service::{RoleClient, RunningService, ServiceError},
    transport::TokioChildProcess,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{process::Command, sync::Mutex, time::timeout};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::{control_center, files::WorkspaceConfig, native_external};

mod hybrid;

const LEGACY_MEMORY_PACKAGE: &str = "@modelcontextprotocol/server-memory@2.2.2";
const NPM_PRESETS: [(&str, &str); 4] = [
    ("chrome-devtools", "chrome-devtools-mcp@1.14.0"),
    (
        "filesystem",
        "@modelcontextprotocol/server-filesystem@2.4.1",
    ),
    ("playwright", "@playwright/mcp@0.0.86"),
    (
        "puppeteer",
        "@modelcontextprotocol/server-puppeteer@2025.5.12",
    ),
];
const UV_PRESETS: [(&str, &str); 1] = [("git-mcp", "mcp-server-git==2026.11.27")];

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
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub native_chrome_dev_tools: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub native_playwright: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playwright_profile: Option<PlaywrightProfile>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hybrid_browsers: bool,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct PlaywrightProfile {
    pub headless: Option<bool>,
    pub executable_path: Option<PathBuf>,
    pub user_data_dir: Option<PathBuf>,
    pub storage_state: Option<PathBuf>,
    pub viewport: Option<PlaywrightViewport>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlaywrightViewport {
    pub width: u32,
    pub height: u32,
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
            .map(|(name, _)| *name)
            .chain(native_external::NAMES)
            .map(str::to_owned)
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

#[derive(Clone)]
struct Settings {
    server: Server,
    npm: Option<&'static str>,
    playwright_context: Option<native_external::PlaywrightContext>,
    probe_browser: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InstalledProviders {
    servers: BTreeMap<String, InstalledProvider>,
    browser: Option<PathBuf>,
    #[serde(default)]
    managed_browser: bool,
    managed_git: Option<PathBuf>,
    #[serde(rename = "ManagedPowerShell")]
    managed_powershell: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InstalledProvider {
    package: String,
    version: String,
    command: PathBuf,
    entry_point: Option<PathBuf>,
}

pub(crate) fn installed_dependency(name: &str) -> Option<PathBuf> {
    let root = control_center::rust_data().join("external-mcp");
    let installed = InstalledProviders::load(&root)?;
    let path = match name {
        "git" => installed.managed_git?,
        "powershell" => installed.managed_powershell?,
        "node" => installed.servers.get("playwright")?.command.clone(),
        _ => return None,
    };
    let path = executable(&path)?.canonicalize().ok()?;
    path.starts_with(root.canonicalize().ok()?).then_some(path)
}

impl InstalledProviders {
    fn load(root: &Path) -> Option<Self> {
        let bytes = std::fs::read(root.join("providers.json")).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn launcher(
        &self,
        root: &Path,
        name: &str,
        spec: &str,
        npm: bool,
    ) -> Option<(PathBuf, Vec<String>)> {
        let (package, version) = if npm {
            spec.rsplit_once('@')?
        } else {
            spec.split_once("==")?
        };
        let server = self.servers.get(name)?;
        if server.package != package || server.version != version {
            return None;
        }
        let root = root.canonicalize().ok()?;
        let command = executable(&server.command)?;
        if !command.canonicalize().ok()?.starts_with(&root) {
            return None;
        }
        let args = match (&server.entry_point, npm) {
            (Some(entry), true)
                if entry.is_absolute()
                    && entry.is_file()
                    && entry.canonicalize().ok()?.starts_with(&root) =>
            {
                vec![entry.to_str()?.to_owned()]
            }
            (None, false) => Vec::new(),
            _ => return None,
        };
        Some((command, args))
    }
}

pub(crate) fn installed_chrome_trace_parser(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let installed = InstalledProviders::load(root)?;
    let spec = NPM_PRESETS
        .iter()
        .find(|(name, _)| *name == "chrome-devtools")?
        .1;
    let (node, args) = installed.launcher(root, "chrome-devtools", spec, true)?;
    let entry = Path::new(args.first()?);
    let processor = entry
        .ancestors()
        .nth(2)?
        .join("processors")
        .join("PerformanceTrace.js");
    if !processor.is_file()
        || !processor
            .canonicalize()
            .ok()?
            .starts_with(root.canonicalize().ok()?)
    {
        return None;
    }
    Some((node, processor))
}

fn preset(
    name: &str,
    workspaces: &[WorkspaceConfig],
    root: &Path,
    installed: Option<&InstalledProviders>,
) -> Result<Settings> {
    preset_mode(name, workspaces, root, installed, false)
}

fn preset_mode(
    name: &str,
    workspaces: &[WorkspaceConfig],
    root: &Path,
    installed: Option<&InstalledProviders>,
    attach: bool,
) -> Result<Settings> {
    let managed = matches!(name, "chrome-devtools" | "playwright")
        && (installed.is_some_and(|pack| pack.managed_browser) || root.join("revision").is_file());
    let probe_browser = managed && !attach;
    let (command, mut args, npm) =
        if let Some((_, package)) = NPM_PRESETS.iter().find(|(id, _)| *id == name) {
            if let Some((command, args)) =
                installed.and_then(|manifest| manifest.launcher(root, name, package, true))
            {
                (command, args, None)
            } else {
                ensure!(
                    !managed,
                    "Thiếu gói {name} đã khóa phiên bản. Chạy Sửa/Cài Full Pack."
                );
                (
                    executable(&root.join("runtime/node/node.exe"))
                        .or_else(|| executable(Path::new("node.exe")))
                        .context("Cần Node.js trong PATH hoặc thư mục runtime của AgentBridge")?,
                    Vec::new(),
                    Some(*package),
                )
            }
        } else if let Some((_, package)) = UV_PRESETS.iter().find(|(id, _)| *id == name) {
            if let Some((command, args)) =
                installed.and_then(|manifest| manifest.launcher(root, name, package, false))
            {
                (command, args, None)
            } else {
                (
                    executable(Path::new("uvx.exe")).context("Cần uvx trong PATH")?,
                    vec![(*package).into()],
                    None,
                )
            }
        } else {
            return Err(anyhow!("Provider chưa được khai báo"));
        };
    if probe_browser {
        let browser = installed
            .and_then(|manifest| manifest.browser.as_deref())
            .filter(|path| path.is_absolute() && executable(path).is_some())
            .and_then(Path::to_str)
            .context("Thiếu trình duyệt cho Full Pack. Chạy Sửa/Cài Full Pack.")?;
        args.extend(["--isolated".into(), "--headless".into()]);
        if name == "chrome-devtools" {
            args.extend([
                "--executablePath".into(),
                browser.into(),
                "--no-usage-statistics".into(),
            ]);
        } else {
            args.extend(["--executable-path".into(), browser.into()]);
        }
    }
    match name {
        "chrome-devtools" | "playwright" if probe_browser => {}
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
        "playwright" => {
            if let Some(browser) = installed
                .and_then(|manifest| manifest.browser.as_deref())
                .filter(|path| path.is_absolute() && executable(path).is_some())
                .and_then(Path::to_str)
            {
                args.extend(["--executable-path".into(), browser.into()]);
            }
        }
        _ => {}
    }
    Ok(Settings {
        npm,
        playwright_context: None,
        probe_browser,
        server: Server {
            command,
            args,
            working_directory: None,
            inherit_env: Vec::new(),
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
        let npm_entry = if let Some(package) = self.npm {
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
            Some(install_npm(name, package, &self.server).await?)
        } else {
            None
        };
        let mut args = self.server.args.iter();
        if let Some(context) = &self.playwright_context {
            let installed_entry = if npm_entry.is_none() {
                args.next()
            } else {
                None
            };
            let entry = npm_entry
                .as_deref()
                .or_else(|| installed_entry.map(|arg| Path::new(arg)))
                .context("Missing pinned Playwright MCP entry point")?;
            command
                .args(["-e", include_str!("external/playwright_context.cjs"), "--"])
                .arg(entry)
                .arg(&context.id)
                .arg(if context.isolated {
                    "isolated"
                } else {
                    "default"
                });
        } else if let Some(entry) = npm_entry {
            command.arg(entry);
        }
        command.args(args);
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

enum Provider {
    Native(native_external::Provider),
    Process(ProcessProvider),
    Hybrid(Box<hybrid::Provider>),
}

struct ProcessProvider {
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
    #[cfg(test)]
    process_id: Option<u32>,
}

impl Host {
    #[cfg(test)]
    pub(crate) async fn hybrid_linked(&self, name: &str) -> bool {
        match self.providers.get(name) {
            Some(Provider::Hybrid(provider)) => provider.is_linked().await,
            _ => false,
        }
    }

    #[cfg(test)]
    pub(crate) async fn provider_process_id(&self, name: &str) -> Option<u32> {
        match self.providers.get(name)? {
            Provider::Process(provider) => provider.running_process_id().await,
            Provider::Hybrid(provider) => provider.running_process_id().await,
            Provider::Native(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) async fn disconnect_hybrid_upstream(&self, name: &str) {
        let Some(Provider::Hybrid(provider)) = self.providers.get(name) else {
            panic!("expected hybrid provider");
        };
        provider.disconnect_process().await;
    }

    #[cfg(test)]
    pub(crate) fn close_playwright_before_dispatch(&self) {
        let Some(Provider::Hybrid(provider)) = self.providers.get("playwright") else {
            panic!("expected hybrid Playwright provider");
        };
        provider.close_before_dispatch();
    }

    #[cfg(test)]
    pub(crate) async fn current_hybrid_playwright_target(
        &self,
    ) -> Result<native_external::BrowserTarget, ErrorData> {
        let Some(Provider::Hybrid(provider)) = self.providers.get("playwright") else {
            panic!("expected hybrid Playwright provider");
        };
        provider.current_playwright_target().await
    }

    pub fn new(config: &Config, workspaces: &[WorkspaceConfig]) -> Self {
        let root = control_center::rust_data().join("external-mcp");
        Self::with_root(config, workspaces, &root)
    }

    pub(crate) fn with_root(config: &Config, workspaces: &[WorkspaceConfig], root: &Path) -> Self {
        let installed = InstalledProviders::load(root);
        let legacy_memory = installed
            .as_ref()
            .and_then(|manifest| manifest.launcher(root, "memory", LEGACY_MEMORY_PACKAGE, true))
            .and_then(|(_, args)| args.into_iter().next())
            .map(PathBuf::from);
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
                        playwright_context: None,
                        probe_browser: false,
                    })
                } else if let Some(native) = native_external::Provider::new(
                    name,
                    root,
                    legacy_memory.clone(),
                    config,
                    installed
                        .as_ref()
                        .and_then(|manifest| manifest.browser.as_deref())
                        .and_then(executable),
                    workspaces,
                ) {
                    if config.hybrid_browsers && hybrid::name_supported(name) {
                        let settings =
                            preset_mode(name, workspaces, root, installed.as_ref(), true)
                                .map_err(|error| error.to_string());
                        return (
                            name.clone(),
                            Provider::Hybrid(Box::new(hybrid::Provider::new(
                                native,
                                settings,
                                hybrid::definition(name),
                            ))),
                        );
                    }
                    return (name.clone(), Provider::Native(native));
                } else {
                    preset(name, workspaces, root, installed.as_ref())
                        .map_err(|error| error.to_string())
                };
                (
                    name.clone(),
                    Provider::Process(ProcessProvider {
                        name: name.clone(),
                        settings,
                        state: Mutex::default(),
                    }),
                )
            })
            .collect();
        Self { providers }
    }

    pub async fn catalogs(&self) -> Vec<Catalog> {
        join_all(self.providers.iter().map(|(name, provider)| async {
            let (tools, error) = match provider {
                Provider::Native(native) => (native.tools(), None),
                Provider::Hybrid(hybrid) => (hybrid.tools(), None),
                Provider::Process(process) => match process.connect().await {
                    Ok(session) => (session.tools.clone(), None),
                    Err(error) => (Vec::new(), Some(error)),
                },
            };
            Catalog {
                provider: name.clone(),
                tools,
                error,
            }
        }))
        .await
    }

    pub async fn call(
        &self,
        request: CallToolRequestParams,
    ) -> Result<CallToolResponse, ErrorData> {
        let (name, tool_name) = request
            .name
            .split_once('.')
            .ok_or_else(|| ErrorData::invalid_params("Unknown AgentBridge tool", None))?;
        let provider = self.providers.get(name).ok_or_else(|| {
            ErrorData::invalid_params("Unknown or disabled external provider", None)
        })?;
        let provider = match provider {
            Provider::Native(native) => {
                #[cfg(test)]
                if let Some(probe) = dispatch_probe("rust") {
                    return Ok(probe);
                }
                let result = native
                    .call(tool_name, request.arguments.unwrap_or_default())
                    .await
                    .map(Into::into);
                #[cfg(test)]
                record_completed_tool(&request.name, "rust", &result);
                return result;
            }
            Provider::Hybrid(hybrid) => {
                #[cfg(test)]
                let tool = request.name.clone();
                let result = hybrid.call(request).await;
                #[cfg(test)]
                record_completed_tool(
                    &tool,
                    if hybrid.delegated_tool() == tool {
                        "node"
                    } else {
                        "rust"
                    },
                    &result,
                );
                return result;
            }
            Provider::Process(process) => process,
        };
        #[cfg(test)]
        if let Some(probe) = dispatch_probe("process") {
            return Ok(probe);
        }
        provider.invoke(request).await
    }
}

#[cfg(test)]
fn record_completed_tool(tool: &str, backend: &str, result: &Result<CallToolResponse, ErrorData>) {
    if std::env::var_os("AGENTBRIDGE_TEST_RECORD_DISPATCH").is_some()
        && matches!(result, Ok(CallToolResponse::Complete(result)) if
            result.is_error != Some(true) && result.structured_content.as_ref().is_none_or(|value| value.get("error").is_none()))
    {
        eprintln!("Completed external tool {backend} {tool}");
    }
}

#[cfg(test)]
tokio::task_local! {
    static PROBE_DISPATCH: ();
}

#[cfg(test)]
fn dispatch_probe(backend: &str) -> Option<CallToolResponse> {
    PROBE_DISPATCH
        .try_with(|_| {
            rmcp::model::CallToolResult::structured(serde_json::json!({"backend":backend})).into()
        })
        .ok()
}

impl ProcessProvider {
    #[cfg(test)]
    async fn running_process_id(&self) -> Option<u32> {
        match &*self.state.lock().await {
            State::Ready(session) if !session.client.is_closed() => session.process_id,
            _ => None,
        }
    }
    fn with_settings(name: &str, settings: Result<Settings, String>) -> Self {
        Self {
            name: name.to_owned(),
            settings,
            state: Mutex::default(),
        }
    }

    async fn invoke(&self, request: CallToolRequestParams) -> Result<CallToolResponse, ErrorData> {
        let session = self
            .connect()
            .await
            .map_err(|error| self.unavailable(error))?;
        self.invoke_session(&session, request, false).await
    }

    async fn invoke_session(
        &self,
        session: &Arc<Session>,
        mut request: CallToolRequestParams,
        recycle_on_timeout: bool,
    ) -> Result<CallToolResponse, ErrorData> {
        if !session.tools.iter().any(|tool| tool.name == request.name) {
            return Err(ErrorData::invalid_params(
                "External provider does not advertise this tool",
                None,
            ));
        }
        let (_, name) = request
            .name
            .split_once('.')
            .expect("validated provider tool name");
        request.name = name.to_owned().into();
        self.call(session, request, recycle_on_timeout).await
    }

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
        let (client, tools, _process_id) = timeout(max_time, async {
            let transport = settings.launch(&self.name).await?;
            let process_id = transport.id();
            let client = client
                .serve(transport)
                .await
                .context("Provider không bắt tay được MCP")?;
            let tools = client
                .peer()
                .list_all_tools_with_max_pages(32)
                .await
                .context("Provider không trả về danh mục công cụ")?;
            if settings.probe_browser {
                let (tool, arguments) = if self.name == "chrome-devtools" {
                    ("list_pages", JsonObject::new())
                } else {
                    ("browser_tabs", [("action".to_owned(), json!("list"))].into_iter().collect())
                };
                let reply = client.peer().call_tool_once(CallToolRequestParams::new(tool)
                    .with_arguments(arguments)).await
                    .context("Provider không khởi động được trình duyệt cô lập")?;
                ensure!(matches!(reply, CallToolResponse::Complete(result) if result.is_error != Some(true)),
                    "Provider không mở được trình duyệt cô lập. Kiểm tra browser hoặc chạy Sửa/Cài Full Pack.");
            }
            Ok::<_, anyhow::Error>((client, tools.items, process_id))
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
        Ok(Session {
            client,
            tools,
            #[cfg(test)]
            process_id: _process_id,
        })
    }

    async fn call(
        &self,
        session: &Arc<Session>,
        request: CallToolRequestParams,
        recycle_on_timeout: bool,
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
                self.discard_session(session).await;
                Err(self.unavailable("Mất kết nối với provider khi gọi tool"))
            }
            Err(_) => {
                if recycle_on_timeout {
                    self.discard_session(session).await;
                }
                Err(self.unavailable("Hết thời gian gọi tool"))
            }
        }
    }

    async fn discard_session(&self, session: &Arc<Session>) {
        let mut state = self.state.lock().await;
        if matches!(&*state, State::Ready(current) if Arc::ptr_eq(current, session)) {
            *state = State::Empty;
        }
    }

    fn unavailable(&self, error: impl std::fmt::Display) -> ErrorData {
        ErrorData::internal_error(format!("External provider '{}': {error}", self.name), None)
    }
}

#[cfg(test)]
pub(crate) async fn test_hybrid_chrome() -> Result<()> {
    hybrid::test_chrome().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_profile_only_shares_tools_from_enabled_presets() -> Result<()> {
        let config: crate::Config = serde_json::from_str(include_str!(
            "../scripts/installer/rust-shared-external.json"
        ))?;
        let providers = Config::default().names();
        let enabled = &config.external_mcp.enabled;
        assert!(enabled.iter().all(|name| providers.contains(name.as_str())));
        let tools = config.gateway.external_tool_allowlist();
        assert_eq!(tools.len(), 87);
        assert!(tools.iter().all(|name| is_shared_name(name)));
        let shared_providers: BTreeSet<_> = tools
            .iter()
            .map(|name| name.split_once('.').unwrap().0)
            .collect();
        assert_eq!(
            shared_providers,
            enabled.iter().map(String::as_str).collect()
        );
        assert!(
            !config.desktop
                && config.workspaces.is_empty()
                && config.external_mcp.servers.is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires an isolated target profile and public HTTPBingo access"]
    async fn target_hybrid_profile_fetches_via_rust_without_python_override() -> Result<()> {
        let profile = env::var_os("AGENTBRIDGE_TEST_TARGET_PROFILE")
            .context("Set the path to the isolated target profile")?;
        let settings: crate::Config = serde_json::from_slice(&std::fs::read(profile)?)?;
        let config = &settings.external_mcp;
        assert!(config.hybrid_browsers);
        assert!(config.enabled.contains("fetch-mcp"));
        assert!(
            config
                .servers
                .keys()
                .all(|name| !config.enabled.contains(name))
        );
        let root = tempfile::tempdir()?;
        let host = Host::with_root(config, &[], root.path());
        assert!(matches!(host.providers["fetch-mcp"], Provider::Native(_)));
        let request = |url| {
            CallToolRequestParams::new("fetch-mcp.fetch").with_arguments(
                serde_json::from_value(json!({"url":url,"timeout_ms":10000})).unwrap(),
            )
        };
        let CallToolResponse::Complete(public) =
            host.call(request("https://httpbingo.org/html")).await?
        else {
            anyhow::bail!("Fetch did not return a complete tool result");
        };
        assert_ne!(public.is_error, Some(true), "{public:?}");
        assert!(public.content.iter().any(|entry| {
            entry
                .as_text()
                .is_some_and(|entry| entry.text.contains("Herman Melville"))
        }));
        let CallToolResponse::Complete(private) = host.call(request("http://127.0.0.1:9/")).await?
        else {
            anyhow::bail!("Fetch did not reject the private destination");
        };
        assert_eq!(private.is_error, Some(true));
        assert!(!host.hybrid_linked("chrome-devtools").await);
        assert!(!host.hybrid_linked("playwright").await);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the isolated target profile"]
    async fn target_hybrid_profile_runs_stateful_tools_in_a_temporary_store() -> Result<()> {
        let profile =
            env::var_os("AGENTBRIDGE_TEST_TARGET_PROFILE").context("Isolated target profile")?;
        let settings: crate::Config = serde_json::from_slice(&std::fs::read(profile)?)?;
        assert!(settings.external_mcp.hybrid_browsers);
        let root = tempfile::tempdir()?;
        let host = Host::with_root(&settings.external_mcp, &[], root.path());
        let calls = [
            (
                "memory.create_entities",
                json!({"entities":[{"name":"A","entityType":"fixture","observations":["created"]},{"name":"B","entityType":"fixture","observations":[]}]}),
            ),
            (
                "memory.create_relations",
                json!({"relations":[{"from":"A","to":"B","relationType":"knows"}]}),
            ),
            (
                "memory.add_observations",
                json!({"observations":[{"entityName":"A","contents":["extra"]}]}),
            ),
            ("memory.search_nodes", json!({"query":"extra"})),
            ("memory.open_nodes", json!({"names":["A","B"]})),
            ("memory.read_graph", json!({})),
            (
                "memory.delete_relations",
                json!({"relations":[{"from":"A","to":"B","relationType":"knows"}]}),
            ),
            (
                "memory.delete_observations",
                json!({"deletions":[{"entityName":"A","observations":["extra"]}]}),
            ),
            ("memory.delete_entities", json!({"entityNames":["A","B"]})),
            (
                "sequential-thinking.sequentialthinking",
                json!({"thought":"Fixture dispatch","nextThoughtNeeded":false,"thoughtNumber":1,"totalThoughts":1}),
            ),
        ];
        for (tool, arguments) in calls {
            assert!(
                settings.gateway.external_tool_allowlist().contains(tool),
                "{tool}"
            );
            let request =
                CallToolRequestParams::new(tool).with_arguments(serde_json::from_value(arguments)?);
            let CallToolResponse::Complete(result) = host.call(request).await? else {
                anyhow::bail!("{tool} did not complete");
            };
            assert_ne!(result.is_error, Some(true), "{tool}: {:?}", result.content);
        }
        Ok(())
    }

    #[tokio::test]
    async fn shared_dispatch_selects_only_two_node_tools_and_honors_explicit_overrides()
    -> Result<()> {
        async fn backend(host: &Host, name: &str) -> Result<String> {
            let request = CallToolRequestParams::new(name.to_owned());
            let CallToolResponse::Complete(result) =
                PROBE_DISPATCH.scope((), host.call(request)).await?
            else {
                anyhow::bail!("Expected a dispatch probe");
            };
            Ok(result
                .structured_content
                .and_then(|value| value["backend"].as_str().map(str::to_owned))
                .context("Selected backend")?)
        }

        let mut config: crate::Config = serde_json::from_str(include_str!(
            "../scripts/installer/rust-shared-external.json"
        ))?;
        let directory = tempfile::tempdir()?;
        let eligible = config.gateway.external_tool_allowlist();
        assert_eq!(eligible.len(), 87);
        let delegated = [
            "chrome-devtools.lighthouse_audit",
            "playwright.browser_run_code_unsafe",
        ];

        for native in [false, true] {
            config.external_mcp.native_chrome_dev_tools = native;
            config.external_mcp.native_playwright = native;
            let host = Host::with_root(&config.external_mcp, &[], directory.path());
            for tool in ["chrome-devtools.list_pages", "playwright.browser_snapshot"] {
                assert_eq!(
                    backend(&host, tool).await?,
                    if native { "rust" } else { "process" }
                );
            }
        }
        config.external_mcp.hybrid_browsers = true;
        config.external_mcp.native_chrome_dev_tools = false;
        config.external_mcp.native_playwright = false;
        let host = Host::with_root(&config.external_mcp, &[], directory.path());
        for tool in eligible {
            let expected = if delegated.contains(&tool.as_str()) {
                "node"
            } else {
                "rust"
            };
            assert_eq!(backend(&host, tool).await?, expected, "{tool}");
        }
        assert!(!host.hybrid_linked("chrome-devtools").await);
        assert!(!host.hybrid_linked("playwright").await);

        for name in ["fetch-mcp", "chrome-devtools", "playwright"] {
            config.external_mcp.servers.insert(
                name.into(),
                serde_json::from_value(json!({
                    "command":"fixture-provider.exe"
                }))?,
            );
        }
        let overridden = Host::with_root(&config.external_mcp, &[], directory.path());
        for tool in delegated.into_iter().chain([
            "fetch-mcp.fetch",
            "chrome-devtools.list_pages",
            "playwright.browser_snapshot",
        ]) {
            assert_eq!(backend(&overridden, tool).await?, "process", "{tool}");
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires installed provider packages in AGENTBRIDGE_TEST_EXTERNAL_ROOT"]
    async fn installed_shared_profile_advertises_all_eighty_seven_tools() -> Result<()> {
        let root = PathBuf::from(
            env::var_os("AGENTBRIDGE_TEST_EXTERNAL_ROOT")
                .context("Set the path to the installed external-mcp directory")?,
        );
        let config: crate::Config = serde_json::from_str(include_str!(
            "../scripts/installer/rust-shared-external.json"
        ))?;
        let eligible = config.gateway.external_tool_allowlist();
        let host = Host::with_root(&config.external_mcp, &[], &root);
        let mut pilot_config = config.external_mcp.clone();
        pilot_config.native_chrome_dev_tools = true;
        pilot_config.native_playwright = true;
        let pilot = Host::with_root(&pilot_config, &[], &root);
        let Some(Provider::Native(native_chrome)) = pilot.providers.get("chrome-devtools") else {
            panic!("Chrome DevTools should use Rust when opted in");
        };
        let Some(Provider::Native(native_playwright)) = pilot.providers.get("playwright") else {
            panic!("Playwright should use Rust when opted in");
        };
        let mut found = BTreeSet::new();
        for catalog in host.catalogs().await {
            assert!(
                catalog.error.is_none(),
                "{}: {:?}",
                catalog.provider,
                catalog.error
            );
            let native_preview = match catalog.provider.as_str() {
                "chrome-devtools" => {
                    assert_eq!(catalog.tools.len(), 33);
                    Some(native_chrome)
                }
                "playwright" => Some(native_playwright),
                _ => None,
            };
            if let Some(preview) = native_preview {
                for native in preview.tools() {
                    let original = catalog
                        .tools
                        .iter()
                        .find(|tool| tool.name == native.name)
                        .expect("tool name must match Node provider");
                    assert_eq!(
                        native.input_schema, original.input_schema,
                        "{}",
                        native.name
                    );
                }
            }
            let shared: Vec<_> = catalog
                .tools
                .into_iter()
                .filter(|tool| {
                    shared_schema_compatible(tool) && eligible.contains(tool.name.as_ref())
                })
                .map(|tool| tool.name.into_owned())
                .collect();
            eprintln!("{}: {} shared tools", catalog.provider, shared.len());
            found.extend(shared);
        }
        assert_eq!(&found, eligible);
        let (command, args) = InstalledProviders::load(&root)
            .and_then(|installed| {
                installed.launcher(
                    &root,
                    "github-mcp",
                    "@modelcontextprotocol/server-github@2025.4.8",
                    true,
                )
            })
            .context("installed pinned GitHub provider")?;
        let github = ProcessProvider::with_settings(
            "github-mcp",
            Ok(Settings {
                server: Server {
                    command,
                    args,
                    working_directory: None,
                    inherit_env: Vec::new(),
                    initialize_timeout_seconds: default_startup(),
                    tool_call_timeout_seconds: default_call(),
                },
                npm: None,
                playwright_context: None,
                probe_browser: false,
            }),
        );
        let upstream_github = github.connect().await.map_err(anyhow::Error::msg)?;
        let Provider::Native(native_github) = &host.providers["github-mcp"] else {
            panic!("GitHub must route to Rust");
        };
        let published_github = native_github.tools();
        for (name, field) in [
            ("create_repository", "description"),
            ("create_issue", "title"),
            ("create_pull_request", "title"),
            ("update_issue", "title"),
        ] {
            let name = format!("github-mcp.{name}");
            let schema = |tools: &[Tool]| {
                tools
                    .iter()
                    .find(|tool| tool.name == name)
                    .expect("GitHub tool")
                    .input_schema
                    .clone()
            };
            let upstream = schema(&upstream_github.tools);
            let native = schema(&published_github);
            assert_eq!(
                native["properties"][field]["type"], upstream["properties"][field]["type"],
                "{name}"
            );
            assert_eq!(native["required"], upstream["required"], "{name}");
            assert_eq!(
                native["additionalProperties"], upstream["additionalProperties"],
                "{name}"
            );
        }
        let mut hybrid_config = config.external_mcp.clone();
        hybrid_config.hybrid_browsers = true;
        let hybrid = Host::with_root(&hybrid_config, &[], &root);
        let hybrid_catalogs = hybrid.catalogs().await;
        let hybrid_shared: Vec<_> = hybrid_catalogs
            .iter()
            .flat_map(|catalog| &catalog.tools)
            .filter(|tool| shared_schema_compatible(tool) && eligible.contains(tool.name.as_ref()))
            .map(|tool| tool.name.to_string())
            .collect();
        assert_eq!(hybrid_shared.len(), 87);
        assert_eq!(
            hybrid_shared.into_iter().collect::<BTreeSet<_>>(),
            *eligible
        );
        assert!(!hybrid.hybrid_linked("chrome-devtools").await);
        assert!(!hybrid.hybrid_linked("playwright").await);
        let delegated: BTreeSet<_> = hybrid
            .providers
            .values()
            .filter_map(|provider| match provider {
                Provider::Hybrid(provider) => Some(provider.delegated_tool()),
                Provider::Native(_) => None,
                Provider::Process(_) => {
                    panic!("Shared Hybrid unexpectedly uses an external process")
                }
            })
            .collect();
        assert_eq!(
            delegated,
            BTreeSet::from([
                "chrome-devtools.lighthouse_audit",
                "playwright.browser_run_code_unsafe",
            ])
        );
        assert_eq!(eligible.len() - delegated.len(), 85);
        let core: BTreeSet<_> = crate::tools::TOOLS.iter().map(|tool| tool.name).collect();
        let built_in: BTreeSet<_> = crate::shared::built_in_tool_names().collect();
        assert_eq!(crate::tools::TOOLS.len(), 90);
        assert_eq!(core.len(), 90);
        assert_eq!(built_in.len(), 100);
        assert_eq!(
            built_in.difference(&core).copied().collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "device_access_claim",
                "device_access_confirm",
                "device_access_invite",
                "device_access_list",
                "device_access_revoke",
                "device_list",
                "device_pair",
                "device_set_default",
                "device_status",
                "device_unpair",
            ])
        );
        let advertised = crate::gateway::external_tools(&hybrid, eligible).await;
        assert_eq!(advertised.len(), 87, "paired Agent advertisement");
        let registered = crate::shared_agents::parse_catalog(&serde_json::to_value(advertised)?)?;
        assert_eq!(
            registered.keys().cloned().collect::<BTreeSet<_>>(),
            *eligible
        );
        for tool in registered.values() {
            assert_eq!(
                tool.input_schema["properties"]["deviceId"]["type"],
                "string"
            );
            assert!(
                !tool
                    .input_schema
                    .get("required")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|required| required.iter().any(|key| key == "deviceId"))
            );
        }
        assert!(!hybrid.hybrid_linked("chrome-devtools").await);
        assert!(!hybrid.hybrid_linked("playwright").await);
        let catalog: BTreeSet<_> = built_in
            .into_iter()
            .chain(registered.keys().map(String::as_str))
            .collect();
        assert_eq!(catalog.len(), 187);
        eprintln!(
            "Shared inventory: 90 core + 10 gateway + 87 external = {} unique tools",
            catalog.len()
        );
        for upstream in ["chrome-devtools", "playwright"] {
            let Provider::Process(process) = &host.providers[upstream] else {
                panic!("default browser provider must remain upstream");
            };
            let installed = process.connect().await.map_err(anyhow::Error::msg)?;
            let pinned = super::hybrid::definition(upstream);
            let actual = installed
                .tools
                .iter()
                .find(|tool| tool.name == pinned.name)
                .expect("hybrid exception must be in the installed catalog");
            assert_eq!(actual.input_schema, pinned.input_schema);
        }
        let native_shared: BTreeSet<_> = pilot
            .providers
            .values()
            .filter_map(|provider| match provider {
                Provider::Native(native) => Some(native.tools()),
                Provider::Hybrid(hybrid) => Some(hybrid.tools()),
                Provider::Process(_) => None,
            })
            .flatten()
            .filter(|tool| shared_schema_compatible(tool) && eligible.contains(tool.name.as_ref()))
            .map(|tool| tool.name.into_owned())
            .collect();
        let remaining = eligible
            .difference(&native_shared)
            .map(String::as_str)
            .collect::<Vec<_>>();
        assert_eq!(
            remaining,
            [
                "chrome-devtools.lighthouse_audit",
                "playwright.browser_run_code_unsafe"
            ]
        );
        eprintln!(
            "{} shared tools have native implementations",
            native_shared.len()
        );
        Ok(())
    }

    #[tokio::test]
    async fn chrome_devtools_native_catalog_is_opt_in_and_honors_overrides() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut config: Config = serde_json::from_value(json!({
            "enabled":["chrome-devtools"],"nativeChromeDevTools":true
        }))?;
        let host = Host::with_root(&config, &[], directory.path());
        let catalogs = host.catalogs().await;
        assert!(catalogs[0].error.is_none());
        let names: BTreeSet<_> = catalogs[0]
            .tools
            .iter()
            .map(|tool| tool.name.as_ref())
            .collect();
        assert_eq!(
            names,
            BTreeSet::from([
                "chrome-devtools.click",
                "chrome-devtools.close_page",
                "chrome-devtools.drag",
                "chrome-devtools.emulate",
                "chrome-devtools.evaluate_script",
                "chrome-devtools.fill",
                "chrome-devtools.fill_form",
                "chrome-devtools.get_console_message",
                "chrome-devtools.get_network_request",
                "chrome-devtools.handle_dialog",
                "chrome-devtools.hover",
                "chrome-devtools.list_console_messages",
                "chrome-devtools.list_network_requests",
                "chrome-devtools.list_pages",
                "chrome-devtools.navigate_page",
                "chrome-devtools.new_page",
                "chrome-devtools.performance_analyze_insight",
                "chrome-devtools.performance_start_trace",
                "chrome-devtools.performance_stop_trace",
                "chrome-devtools.press_key",
                "chrome-devtools.resize_page",
                "chrome-devtools.select_page",
                "chrome-devtools.take_heapsnapshot",
                "chrome-devtools.take_screenshot",
                "chrome-devtools.take_snapshot",
                "chrome-devtools.type_text",
                "chrome-devtools.upload_file",
                "chrome-devtools.wait_for",
            ])
        );
        config.native_chrome_dev_tools = false;
        let host = Host::with_root(&config, &[], directory.path());
        assert!(matches!(
            host.providers["chrome-devtools"],
            Provider::Process(_)
        ));

        config.native_chrome_dev_tools = true;
        config.servers.insert(
            "chrome-devtools".into(),
            serde_json::from_value(json!({
                "command": directory.path().join("custom-chrome-provider.exe")
            }))?,
        );
        let host = Host::with_root(&config, &[], directory.path());
        assert!(matches!(
            host.providers["chrome-devtools"],
            Provider::Process(_)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn context7_defaults_to_native_and_respects_an_explicit_override() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut config = Config {
            enabled: BTreeSet::from(["context7".into()]),
            ..Default::default()
        };
        let native = Host::with_root(&config, &[], directory.path())
            .catalogs()
            .await;
        assert_eq!(native[0].tools.len(), 2);
        assert!(native[0].error.is_none());

        config.servers.insert(
            "context7".into(),
            Server {
                command: directory.path().join("uninstalled-custom-context7.exe"),
                args: Vec::new(),
                working_directory: None,
                inherit_env: Vec::new(),
                initialize_timeout_seconds: 1,
                tool_call_timeout_seconds: 1,
            },
        );
        let custom = Host::with_root(&config, &[], directory.path())
            .catalogs()
            .await;
        assert!(custom[0].tools.is_empty());
        assert!(custom[0].error.is_some());
        Ok(())
    }

    #[test]
    fn installed_launchers_match_the_pinned_package_and_stay_in_the_install_directory() -> Result<()>
    {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("external-mcp");
        std::fs::create_dir(&root)?;
        let command = root.join("node.exe");
        let entry = root.join("main.js");
        let outside = directory.path().join("outside.js");
        for path in [&command, &entry, &outside] {
            std::fs::write(path, [])?;
        }
        let mut installed = InstalledProviders {
            servers: BTreeMap::from([(
                "playwright".into(),
                InstalledProvider {
                    package: "@playwright/mcp".into(),
                    version: "0.0.86".into(),
                    command: command.clone(),
                    entry_point: Some(entry.clone()),
                },
            )]),
            browser: None,
            managed_browser: false,
            managed_git: None,
            managed_powershell: None,
        };
        let spec = "@playwright/mcp@0.0.86";
        let settings = preset("playwright", &[], &root, Some(&installed))?;
        assert_eq!(settings.server.command, command);
        assert_eq!(settings.server.args, [entry.to_str().unwrap()]);
        assert!(settings.npm.is_none());
        assert!(
            installed
                .launcher(&root, "playwright", "@playwright/mcp@0.0.85", true)
                .is_none()
        );
        installed.servers.get_mut("playwright").unwrap().entry_point = Some(outside);
        assert!(
            installed
                .launcher(&root, "playwright", spec, true)
                .is_none()
        );
        Ok(())
    }
}
