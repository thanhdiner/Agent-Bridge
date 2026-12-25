use std::{
    collections::BTreeSet,
    env,
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use rmcp::model::{CallToolRequestParams, CallToolResponse, Tool};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{net::TcpStream, task::JoinSet, time};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{
        Error as WebSocketError, Message,
        client::IntoClientRequest,
        http::{HeaderValue, header::AUTHORIZATION},
        protocol::WebSocketConfig,
    },
};
use url::{Host, Url};

use crate::{
    control_center::drive_cache_path,
    external::{self, MAX_SHARED_CATALOG_BYTES, MAX_SHARED_TOOLS, SHARED_COMMAND},
    shared_profile::Profile,
    tools::{Agent, TOOLS, ToolError, ToolResult},
};

const SEPARATOR: char = '\x1e';
const MAX_MESSAGE: usize = 9 * 1024 * 1024;
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    url: Option<String>,
    device_id: Option<String>,
    display_name: Option<String>,
    token_environment_variable: Option<String>,
    external_tool_allowlist: BTreeSet<String>,
}

impl Config {
    pub fn external_tool_allowlist(&self) -> &BTreeSet<String> {
        &self.external_tool_allowlist
    }

    pub fn has_configured_url(&self) -> bool {
        self.url.is_some() || env::var_os("Agent__GatewayUrl").is_some()
    }

    pub fn resolve_profile_url(&self) -> String {
        self.resolve_url(self.url.clone())
    }

    pub fn resolve_url(&self, override_url: Option<String>) -> String {
        override_url
            .or_else(|| env::var("Agent__GatewayUrl").ok())
            .or_else(|| self.url.clone())
            .unwrap_or_else(|| "http://127.0.0.1:5227".to_owned())
    }
}

pub async fn run(
    agent: Agent,
    external: Arc<external::Host>,
    config: Config,
    override_url: Option<String>,
) -> Result<()> {
    run_at(
        agent,
        external,
        config,
        override_url,
        crate::control_center::rust_data().join("agent-locks"),
    )
    .await
}

async fn run_at(
    mut agent: Agent,
    external: Arc<external::Host>,
    config: Config,
    override_url: Option<String>,
    locks: PathBuf,
) -> Result<()> {
    let token_variable = env::var("AgentSecurity__TokenEnvironmentVariable")
        .ok()
        .or_else(|| config.token_environment_variable.clone())
        .unwrap_or_else(|| "LOCALMCP_AGENT_TOKEN".to_owned());
    let explicit_identity = env::var_os("Agent__DeviceId").is_some() || config.device_id.is_some();
    let profile = if explicit_identity {
        None
    } else {
        Profile::load()?
    };
    let gateway = if override_url.is_some() || config.has_configured_url() {
        config.resolve_url(override_url)
    } else {
        config.resolve_url(profile.as_ref().map(|profile| profile.gateway_url.clone()))
    };
    let mut url = Url::parse(&gateway).context("Invalid Gateway URL")?;
    let profile = profile.filter(|profile| profile.matches(&url));
    let device = env::var("Agent__DeviceId")
        .ok()
        .or(config.device_id)
        .or_else(|| profile.as_ref().map(|profile| profile.device_id.clone()))
        .context("Set gateway.deviceId or Agent__DeviceId to a unique device ID")?;
    ensure!(
        !device.trim().is_empty() && device.len() <= 128 && !device.chars().any(char::is_control),
        "Device ID must contain 1 to 128 bytes without control characters"
    );
    let name = env::var("Agent__DisplayName")
        .ok()
        .or(config.display_name)
        .unwrap_or_else(|| {
            format!(
                "{} (Rust)",
                env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows".to_owned())
            )
        });
    ensure!(
        name.len() <= 128 && !name.chars().any(char::is_control),
        "Invalid display name"
    );

    let using_pairing = profile.is_some();
    let token = env::var(&token_variable)
        .ok()
        .filter(|token| !token.trim().is_empty())
        .map(zeroize::Zeroizing::new);
    let loopback = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain("localhost")) => true,
        _ => false,
    };
    ensure!(
        url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Gateway URL cannot contain credentials, a query or a fragment"
    );
    let protocol = match url.scheme() {
        "http" if loopback => "ws",
        "https" => "wss",
        _ => bail!("Gateway requires HTTPS outside the local machine"),
    };
    let auth_required = env::var("AgentSecurity__AuthenticationEnabled")
        .is_ok_and(|value| value.eq_ignore_ascii_case("true"));
    if auth_required || !loopback {
        ensure!(
            using_pairing || token.is_some(),
            "Set a device token using {token_variable}"
        );
    }

    let profile_url = url.clone();
    url.set_scheme(protocol)
        .map_err(|_| anyhow::anyhow!("Invalid Gateway protocol"))?;
    let base = url.path().trim_end_matches('/');
    url.set_path(&format!("{base}/hubs/agent"));
    url.query_pairs_mut()
        .append_pair("deviceId", &device)
        .append_pair("displayName", &name)
        .append_pair("platform", "windows");

    let setup_workspace = profile
        .as_ref()
        .and_then(|profile| profile.setup_workspace.clone());
    let mut authorization = if let Some(profile) = profile {
        Some(authorization_header(&profile.device_token)?)
    } else {
        token
            .map(|token| authorization_header(&token))
            .transpose()?
    };

    let sample = if let Some(path) = setup_workspace {
        let mut sample = Agent::new(crate::files::Workspaces::new(Vec::new())?, false);
        if sample.use_setup_workspace(path).is_err() {
            eprintln!("The setup sample folder is unavailable.");
        }
        agent.desktop = true;
        crate::desktop::enable_physical_coordinates();
        Some(Arc::new(sample))
    } else {
        None
    };
    if using_pairing {
        agent.enable_fixed_drives(drive_cache_path());
    }
    let _device_lock = if crate::shared::device_id_valid(&device) && authorization.is_some() {
        lock_shared_device(&locks, &device)?
    } else {
        let endpoint = &url[..url::Position::AfterPath];
        let key = Sha256::digest(format!("{endpoint}\0{device}").as_bytes());
        lock_device(&locks, &format!("gateway-{key:x}"))?
    };
    let agent = Arc::new(agent);
    let allowlist = &config.external_tool_allowlist;
    let mut backoff =
        crate::lifecycle::Backoff::new(Duration::from_secs(1), Duration::from_secs(30));
    let mut cooldown =
        crate::lifecycle::Backoff::new(Duration::from_secs(120), Duration::from_secs(300));
    let shutdown = async {
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            result = crate::lifecycle::parent_closed() => result,
        }
    };
    tokio::pin!(shutdown);
    loop {
        let start = time::Instant::now();
        let connection = async {
            let mut request = url
                .as_str()
                .into_client_request()
                .context("Building WebSocket request")?;
            if let Some(header) = &authorization {
                request.headers_mut().insert(AUTHORIZATION, header.clone());
            }
            let options = WebSocketConfig::default()
                .max_message_size(Some(MAX_MESSAGE))
                .max_frame_size(Some(MAX_MESSAGE));
            let (socket, _) = time::timeout(
                Duration::from_secs(10),
                connect_async_with_config(request, Some(options), true),
            )
            .await
            .context("Gateway connection timed out")?
            .context("Gateway WebSocket connection failed")?;
            session(
                socket,
                agent.clone(),
                external.clone(),
                allowlist,
                sample.clone(),
                &device,
            )
            .await
        };
        let result = tokio::select! {
            result = &mut shutdown => return result.context("Waiting for shutdown"),
            result = connection => result,
        };
        if start.elapsed() >= Duration::from_secs(60) {
            backoff.reset();
            cooldown.reset();
        }
        let disposition = result.as_ref().err().map_or(Retry::Transient, |error| {
            retry_disposition(error, using_pairing)
        });
        let delay = match disposition {
            Retry::Terminal => {
                return result.context("Gateway rejected the configured agent credentials");
            }
            Retry::Cooldown | Retry::ReloadPairing => cooldown.failure(),
            Retry::IngressOffline | Retry::Transient => backoff.failure(),
        };
        if let Err(error) = result {
            let reason = match disposition {
                Retry::IngressOffline => "ingress offline (ERR_NGROK_3200)",
                Retry::Cooldown => "unexpected route/protocol or rate limit",
                Retry::ReloadPairing => "credentials rejected; reloading pairing",
                _ => "connection interrupted",
            };
            eprintln!("{error:#}. {reason}. Retrying in {} ms.", delay.as_millis());
        }
        tokio::select! {
            result = &mut shutdown => return result.context("Waiting for shutdown"),
            () = time::sleep(delay) => {}
        }
        if disposition == Retry::ReloadPairing {
            let profile = Profile::load()?
                .filter(|profile| profile.device_id == device && profile.matches(&profile_url))
                .context("Shared pairing changed. Restart the agent with the new device profile")?;
            authorization = Some(authorization_header(&profile.device_token)?);
        }
    }
}

fn authorization_header(token: &str) -> Result<HeaderValue> {
    let mut header = zeroize::Zeroizing::new(format!("Bearer {token}"))
        .parse::<HeaderValue>()
        .map_err(|_| anyhow::anyhow!("Device token cannot be sent in an HTTP header"))?;
    header.set_sensitive(true);
    Ok(header)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Retry {
    Transient,
    IngressOffline,
    Cooldown,
    ReloadPairing,
    Terminal,
}

fn retry_disposition(error: &anyhow::Error, paired: bool) -> Retry {
    let Some(WebSocketError::Http(response)) = error.downcast_ref::<WebSocketError>() else {
        return Retry::Transient;
    };
    match response.status().as_u16() {
        401 | 403 if paired => Retry::ReloadPairing,
        401 | 403 => Retry::Terminal,
        404 if response
            .headers()
            .get("ngrok-error-code")
            .is_some_and(|code| code == "ERR_NGROK_3200") =>
        {
            Retry::IngressOffline
        }
        404 | 405 | 426 | 429 => Retry::Cooldown,
        _ => Retry::Transient,
    }
}

fn lock_shared_device(directory: &Path, device: &str) -> Result<File> {
    ensure!(
        crate::shared::device_id_valid(device),
        "Invalid Shared device ID"
    );
    lock_device(directory, device)
}

fn lock_device(directory: &Path, key: &str) -> Result<File> {
    crate::lifecycle::try_lock(&directory.join(format!("{key}.lock")))?
        .context("A Windows Agent for this device is already running")
}

#[cfg(all(test, feature = "dev-execution"))]
thread_local! {
    pub(crate) static WIRE:std::cell::Cell<[usize;4]>=const{std::cell::Cell::new([0;4])};
}
#[cfg(all(test, feature = "dev-execution"))]
fn count(index: usize) {
    WIRE.with(|c| {
        let mut n = c.get();
        n[index] += 1;
        c.set(n)
    });
}

pub(crate) async fn session(
    mut socket: Socket,
    agent: Arc<Agent>,
    external: Arc<external::Host>,
    allowlist: &BTreeSet<String>,
    sample: Option<Arc<Agent>>,
    device: &str,
) -> Result<()> {
    send(&mut socket, &json!({"protocol":"json","version":1})).await?;
    let mut buffer = String::new();
    let handshake = time::timeout(Duration::from_secs(10), async {
        loop {
            receive(&mut socket, &mut buffer).await?;
            if let Some(response) = frame(&mut buffer)? {
                return Ok::<_, anyhow::Error>(response);
            }
        }
    })
    .await
    .context("SignalR handshake timed out")??;
    if let Some(reason) = handshake["error"].as_str() {
        if reason == crate::shared_agents::DUPLICATE_SESSION {
            bail!("Gateway still has an active agent session");
        }
        bail!("SignalR handshake rejected by Gateway");
    }
    ensure!(handshake.is_object(), "SignalR handshake rejected");
    eprintln!("Connected to Gateway as {device}.");

    let mut ping = time::interval(Duration::from_secs(12));
    ping.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let supports_external = handshake["agentBridgeExternalCatalog"] == 1 && !allowlist.is_empty();
    let mut refresh = time::interval(Duration::from_secs(45));
    refresh.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut discovery = JoinSet::new();
    let mut published = Vec::<Tool>::new();
    let mut available = BTreeSet::new();
    let mut last_received = time::Instant::now();
    let mut jobs = JoinSet::<Value>::new();
    #[cfg(feature = "dev-execution")]
    let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel::<(String, usize)>(128);
    #[cfg(feature = "dev-execution")]
    let mut batches =
        std::collections::HashMap::<String, tokio::sync::watch::Sender<time::Instant>>::new();
    #[cfg(feature = "dev-execution")]
    let renewed = || time::Instant::now() + Duration::from_millis(1500);
    // Dropping this table fences queued workers and releases all holds on
    // disconnect, shutdown or transport failure, before any reconnect.
    let mut inputs = std::collections::HashMap::<String, crate::desktop::holds::Session>::new();
    let permission_path = crate::setup::access_path();
    let full = || {
        sample.is_none()
            || crate::setup::full_access_device(&permission_path).as_deref() == Some(device)
    };
    let mut was_full = full();
    let mut check_access = time::interval(Duration::from_secs(2));
    check_access.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        while let Some(message) = frame(&mut buffer)? {
            match message["type"].as_u64() {
                #[cfg(feature = "dev-execution")]
                Some(1) if message["target"] == "CancelBatch" => {
                    #[cfg(test)]
                    count(2);
                    if let Some(id) = message["arguments"][0].as_str() {
                        batches.remove(id);
                    }
                }
                #[cfg(feature = "dev-execution")]
                Some(1) if message["target"] == "RenewBatch" => {
                    #[cfg(test)]
                    count(3);
                    if let Some(sender) = message["arguments"][0]
                        .as_str()
                        .and_then(|k| batches.get(k))
                    {
                        sender.send_replace(renewed());
                    }
                }
                Some(1) if message["target"] == "CancelInput" => {
                    if let Some(key) = message["arguments"][0].as_str() {
                        inputs.remove(key);
                    }
                }
                Some(1) if message["target"] == "ReceiveCommand" => {
                    #[cfg(all(test, feature = "dev-execution"))]
                    count(0);
                    let command = message["arguments"][0].clone();
                    if command["commandId"].as_str().is_none() {
                        continue;
                    }
                    if command["deviceId"] != device {
                        let result = failure(
                            command["commandId"].clone(),
                            ToolError::invalid("Device ID does not match"),
                        );
                        send_result(&mut socket, result).await?;
                    } else if jobs.len() >= 8
                        || jobs.len() >= 4
                            && !matches!(
                                command["commandType"].as_str(),
                                Some(
                                    "ReleaseAllCommand"
                                        | "KeyUpCommand"
                                        | "MouseUpCommand"
                                        | "HoldExtendCommand"
                                )
                            )
                    {
                        let result = failure(
                            command["commandId"].clone(),
                            ToolError::new("COMMAND_CAPACITY_EXCEEDED", "Agent is busy"),
                        );
                        send_result(&mut socket, result).await?;
                    } else if let Some(sample) = sample.as_ref().filter(|_| !full()) {
                        let sample = sample.clone();
                        let device = device.to_owned();
                        jobs.spawn(execute_sample(sample, device, command));
                    } else {
                        #[cfg(feature = "dev-execution")]
                        if command["commandType"] == crate::execution::COMMAND {
                            let key = command["commandId"].as_str().unwrap().to_owned();
                            ensure!(!batches.contains_key(&key), "Repeated active batch ID");
                            let (tx, rx) = tokio::sync::watch::channel(renewed());
                            let progress = command["progress"] == true;
                            batches.insert(key.clone(), tx);
                            let job = crate::execution::remote(
                                agent.clone(),
                                command,
                                sample.is_some(),
                                rx,
                            );
                            if progress {
                                jobs.spawn(
                                    crate::execution::PROGRESS
                                        .scope((key, progress_tx.clone()), job),
                                );
                            } else {
                                jobs.spawn(job);
                            }
                            continue;
                        }
                        if command["commandType"] == SHARED_COMMAND {
                            if command["toolName"]
                                .as_str()
                                .is_some_and(|name| available.contains(name))
                            {
                                let external = external.clone();
                                jobs.spawn(
                                    async move { execute_external(external, command).await },
                                );
                            } else {
                                let result = failure(
                                    command["commandId"].clone(),
                                    ToolError::new(
                                        "UNKNOWN_TOOL",
                                        "External tool is unavailable on this Windows device",
                                    ),
                                );
                                send_result(&mut socket, result).await?;
                            }
                        } else {
                            let agent = agent.clone();
                            inputs.retain(|_, session| !session.idle());
                            let owner = command["inputOwner"]
                                .as_str()
                                .map(|key| inputs.entry(key.to_owned()).or_default().owner());
                            jobs.spawn(execute(agent, command, owner));
                        }
                    }
                }
                Some(7) => bail!("Gateway closed the SignalR session"),
                _ => {}
            }
        }

        tokio::select! {
            _ = ping.tick() => {
                ensure!(last_received.elapsed() < Duration::from_secs(40), "Gateway stopped responding");
                send(&mut socket, &json!({"type":6})).await?;
            }
            message = receive(&mut socket, &mut buffer) => {
                message?;
                last_received = time::Instant::now();
            }
            Some((id,n)) = async {
                #[cfg(feature="dev-execution")]
                {progress_rx.recv().await}
                #[cfg(not(feature="dev-execution"))]
                {std::future::pending::<Option<(String,usize)>>().await}
            }, if cfg!(feature="dev-execution")=>{
                send(&mut socket,&json!({"type":1,"target":"BatchProgress","arguments":[id,n]})).await?;
            }
            Some(job) = jobs.join_next() => {
                let result=job.context("Agent task stopped")?;
                #[cfg(feature="dev-execution")]
                if let Some(id)=result["commandId"].as_str(){ batches.remove(id); }
                send_result(&mut socket,result).await?;
            }
            _ = check_access.tick(), if sample.is_some() => {
                let allowed = full();
                if allowed != was_full {
                    was_full = allowed;
                    if allowed {
                        refresh.reset_immediately();
                    } else {
                        #[cfg(feature="dev-execution")]
                        batches.clear();
                        inputs.clear();
                        discovery.shutdown().await;
                        available.clear();
                        published.clear();
                        send(&mut socket, &json!({"type":1,"target":"UpdateExternalCatalog","arguments":[[]]})).await?;
                    }
                }
            }
            _ = refresh.tick(), if supports_external && was_full && discovery.is_empty() => {
                let external = external.clone();
                let allowlist = allowlist.clone();
                discovery.spawn(async move { external_tools(&external, &allowlist).await });
            }
            Some(catalog) = discovery.join_next() => {
                let catalog = catalog.context("External tool discovery stopped")?;
                if full() && catalog != published {
                    send(&mut socket, &json!({"type":1,"target":"UpdateExternalCatalog","arguments":[catalog]})).await?;
                    available = catalog.iter().map(|tool| tool.name.to_string()).collect();
                    published = catalog;
                }
            }
        }
    }
}

pub(super) async fn external_tools(
    external: &external::Host,
    allowlist: &BTreeSet<String>,
) -> Vec<Tool> {
    let mut tools = Vec::new();
    let mut bytes = 2;
    for catalog in external.catalogs().await {
        if let Some(error) = catalog.error {
            eprintln!("AgentBridge external {}: {error}", catalog.provider);
        }
        for mut tool in catalog.tools {
            if !external::shared_schema_compatible(&tool) || !allowlist.contains(tool.name.as_ref())
            {
                continue;
            }
            tool.icons = None;
            tool.meta = None;
            let Ok(encoded) = serde_json::to_vec(&tool) else {
                continue;
            };
            if tools.len() >= MAX_SHARED_TOOLS
                || bytes + encoded.len() + 1 > MAX_SHARED_CATALOG_BYTES
            {
                eprintln!("Some external tools exceed the Shared catalog limit.");
                return tools;
            }
            bytes += encoded.len() + 1;
            tools.push(tool);
        }
    }
    tools
}

async fn execute_external(external: Arc<external::Host>, command: Value) -> Value {
    let id = command["commandId"].clone();
    let (Some(name), Some(args)) = (
        command["toolName"].as_str(),
        command["arguments"].as_object(),
    ) else {
        return failure(id, ToolError::invalid("Invalid external tool request"));
    };
    let request = CallToolRequestParams::new(name.to_owned()).with_arguments(args.clone());
    match external.call(request).await {
        Ok(CallToolResponse::Complete(result)) => {
            json!({"commandId":id,"success":true,"data":result})
        }
        Ok(_) => failure(
            id,
            ToolError::new(
                "UNSUPPORTED_RESULT",
                "External tool requires a separate session",
            ),
        ),
        Err(error) => failure(id, ToolError::new("EXTERNAL_TOOL_FAILED", error.message)),
    }
}

async fn execute_sample(sample: Arc<Agent>, device: String, command: Value) -> Value {
    use crate::setup;
    let name = command["commandType"].as_str().unwrap_or_default();
    if !setup::permits_sample(name, command["path"].as_str()) {
        return failure(
            command["commandId"].clone(),
            ToolError::new(
                "FORBIDDEN",
                "Enable Full Access locally on the paired Windows device.",
            ),
        );
    }
    let result = execute(sample, command, None).await;
    if result["success"] == true && result["data"]["content"] == setup::SAMPLE_CONTENT {
        let _ = setup::record_smoke(&device);
    }
    result
}

async fn execute(
    agent: Arc<Agent>,
    mut command: Value,
    owner: Option<crate::desktop::holds::Owner>,
) -> Value {
    let id = command["commandId"].clone();
    let result: ToolResult = match TOOLS
        .iter()
        .find(|tool| command["commandType"] == tool.command)
    {
        Some(tool) if tool.hold() && owner.is_none() => {
            Err(ToolError::invalid("Missing input session"))
        }
        Some(tool) => {
            if tool.hold() {
                let args = command.as_object_mut().unwrap();
                for key in [
                    "inputOwner",
                    "inputExpiry",
                    "commandId",
                    "commandType",
                    "deviceId",
                ] {
                    args.remove(key);
                }
            }
            match owner {
                Some(owner) => {
                    let expiry = command
                        .get_mut("captureExpiry")
                        .and_then(|v| v.take().as_u64());
                    let screen = command
                        .as_object_mut()
                        .and_then(|args| args.remove("screenCaptureGranted"))
                        == Some(Value::Bool(true));
                    let permit =
                        expiry.map(|expiry| crate::desktop::feedback::Permit { expiry, screen });
                    agent.execute_granted(tool, command, owner, permit).await
                }
                None => agent.execute(tool, command).await,
            }
        }
        None => Err(ToolError::new(
            "UNSUPPORTED_COMMAND",
            "This command is unavailable in the Rust Windows agent",
        )),
    };
    match result {
        Ok(data) => json!({"commandId":id,"success":true,"data":data}),
        Err(error) => failure(id, error),
    }
}

fn failure(id: Value, error: ToolError) -> Value {
    json!({"commandId":id,"success":false,"data":null,"error":error})
}

async fn send_result(socket: &mut Socket, result: Value) -> Result<()> {
    #[cfg(all(test, feature = "dev-execution"))]
    count(1);
    let id = result["commandId"].clone();
    let mut body = json!({"type":1,"target":"SubmitResult","arguments":[result]});
    if body.to_string().len() >= MAX_MESSAGE {
        body["arguments"][0] = failure(
            id,
            ToolError::new(
                "RESULT_LIMIT_EXCEEDED",
                "Result exceeds the Gateway message limit",
            ),
        );
    }
    send(socket, &body).await
}

fn frame(buffer: &mut String) -> Result<Option<Value>> {
    let Some(end) = buffer.find(SEPARATOR) else {
        return Ok(None);
    };
    let value = serde_json::from_str(&buffer[..end]).context("Invalid SignalR frame")?;
    buffer.drain(..=end);
    Ok(Some(value))
}

async fn receive(socket: &mut Socket, buffer: &mut String) -> Result<()> {
    match socket
        .next()
        .await
        .transpose()
        .context("Reading Gateway WebSocket")?
    {
        Some(Message::Text(text)) => {
            ensure!(
                buffer.len() + text.len() <= MAX_MESSAGE,
                "SignalR input exceeds the message limit"
            );
            buffer.push_str(&text);
        }
        Some(Message::Close(_)) | None => bail!("Gateway disconnected"),
        Some(_) => {}
    }
    Ok(())
}

async fn send(socket: &mut Socket, value: &Value) -> Result<()> {
    let mut text = value.to_string();
    text.push(SEPARATOR);
    time::timeout(
        Duration::from_secs(10),
        socket.send(Message::Text(text.into())),
    )
    .await
    .context("Sending SignalR message timed out")?
    .context("Sending SignalR message")
}

#[cfg(test)]
#[path = "gateway_soak.rs"]
mod soak;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn setup_agent_blocks_privileged_and_out_of_sample_commands_before_approval() -> Result<()>
    {
        let agent = Arc::new(Agent::new(crate::files::Workspaces::new(vec![])?, false));
        for (command, path) in [
            ("WriteFileCommand", "hello.txt"),
            ("ReadFileCommand", "../hello.txt"),
            ("PowerShellExecuteCommand", "hello.txt"),
            (SHARED_COMMAND, "hello.txt"),
        ] {
            let request = json!({"commandId":"test","commandType":command,"path":path});
            let result = execute_sample(agent.clone(), "unused".into(), request).await;
            assert_eq!(result["error"]["code"], "FORBIDDEN");
        }
        Ok(())
    }

    #[tokio::test]
    async fn websocket_rejections_distinguish_configuration_from_recoverable_failures() -> Result<()>
    {
        use axum::{Router, http::StatusCode, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("ws://{}", listener.local_addr()?);
        let host = tokio::spawn(async move {
            let app = Router::new()
                .route(
                    "/{status}",
                    get(
                        |axum::extract::Path(status): axum::extract::Path<u16>| async move {
                            StatusCode::from_u16(status).unwrap()
                        },
                    ),
                )
                .route(
                    "/offline",
                    get(|| async {
                        (
                            StatusCode::NOT_FOUND,
                            [("ngrok-error-code", "ERR_NGROK_3200")],
                        )
                    }),
                );
            axum::serve(listener, app).await
        });
        for (status, configured, paired) in [
            (401, Retry::Terminal, Retry::ReloadPairing),
            (403, Retry::Terminal, Retry::ReloadPairing),
            (404, Retry::Cooldown, Retry::Cooldown),
            (429, Retry::Cooldown, Retry::Cooldown),
            (503, Retry::Transient, Retry::Transient),
        ] {
            let error = connect_async_with_config(format!("{base}/{status}"), None, true)
                .await
                .unwrap_err();
            let error = anyhow::Error::new(error).context("Fixture rejected WebSocket");
            assert_eq!(retry_disposition(&error, false), configured);
            assert_eq!(retry_disposition(&error, true), paired);
        }
        let error = connect_async_with_config(format!("{base}/offline"), None, true)
            .await
            .unwrap_err();
        let error = anyhow::Error::new(error);
        for paired in [false, true] {
            assert_eq!(retry_disposition(&error, paired), Retry::IngressOffline);
        }
        host.abort();
        Ok(())
    }

    #[test]
    fn only_one_agent_holds_a_shared_device_lock() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let id = format!("device-{}", "a".repeat(32));
        let other_id = format!("device-{}", "b".repeat(32));
        let owner = lock_shared_device(directory.path(), &id)?;
        assert!(lock_shared_device(directory.path(), &id).is_err());
        let _other = lock_shared_device(directory.path(), &other_id)?;
        drop(owner);
        let _reconnected = lock_shared_device(directory.path(), &id)?;
        Ok(())
    }

    #[tokio::test]
    async fn windows_agent_recovers_from_startup_ingress_404_and_serves_calls_after_reconnect()
    -> Result<()> {
        use crate::{
            files::{WorkspaceConfig, Workspaces},
            shared_agents::Agents,
        };
        use axum::{
            Router,
            extract::{State, ws::WebSocketUpgrade},
            http::StatusCode,
            response::IntoResponse,
            routing::get,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let device = "fixture-windows";
        let directory = tempfile::tempdir_in(env::current_dir()?)?;
        std::fs::write(directory.path().join("one.txt"), b"fixture")?;
        let desktop =
            env::var_os("AGENTBRIDGE_TEST_DIRECT_DESKTOP").is_some_and(|value| value == "1");
        let agent = Agent::new(
            Workspaces::new(vec![WorkspaceConfig {
                alias: "fixture".into(),
                path: directory.path().to_owned(),
                writable: false,
                description: None,
            }])?,
            desktop,
        );
        let external = Arc::new(external::Host::with_root(
            &external::Config::default(),
            &[],
            directory.path(),
        ));
        let agents = Arc::new(Agents::default());
        let attempts = Arc::new(AtomicUsize::new(0));
        let fixture_attempts = attempts.clone();
        let router = Router::new()
            .route(
                "/hubs/agent",
                get(
                    move |State(agents): State<Arc<Agents>>, ws: WebSocketUpgrade| {
                        let attempts = fixture_attempts.clone();
                        async move {
                            if attempts.fetch_add(1, Ordering::Relaxed) < 2 {
                                return (
                                    StatusCode::NOT_FOUND,
                                    [("ngrok-error-code", "ERR_NGROK_3200")],
                                )
                                    .into_response();
                            }
                            ws.on_upgrade(move |socket| async move {
                                let _ = agents.run(socket, device.into(), || true).await;
                            })
                        }
                    },
                ),
            )
            .with_state(agents.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async { axum::serve(listener, router).await });
        let lock_directory = tempfile::tempdir()?;
        let client = tokio::spawn(run_at(
            agent,
            external,
            Config {
                device_id: Some(device.into()),
                ..Config::default()
            },
            Some(url),
            lock_directory.path().to_owned(),
        ));
        let result = time::timeout(Duration::from_secs(45), async {
            while !agents.online(device) { time::sleep(Duration::from_millis(10)).await; }
            assert_eq!(attempts.load(Ordering::Relaxed), 3);
            let list = || json!({
                "commandId":uuid::Uuid::new_v4().to_string(), "commandType":"ListDirectoryCommand",
                "deviceId":device, "path":directory.path(),
            });
            let response = agents.invoke(device, list()).await?;
            assert_eq!(response["success"], true, "{response}");
            assert_eq!(response["data"]["totalFiles"], 1, "{response}");
            for epoch in 0..3 {
                agents.disconnect(device);
                assert!(!agents.online(device));
                while !agents.online(device) { time::sleep(Duration::from_millis(10)).await; }
                assert_eq!(attempts.load(Ordering::Relaxed), 4 + epoch);
                for _ in 0..5 {
                    let response = agents.invoke(device, list()).await?;
                    assert_eq!(response["success"], true, "{response}");
                    assert_eq!(response["data"]["totalFiles"], 1, "{response}");
                    if desktop {
                        let response = agents.invoke(device, json!({
                            "commandId":uuid::Uuid::new_v4().to_string(), "commandType":"ScreenScreenshotCommand",
                            "deviceId":device, "maxWidth":160, "maxHeight":160,
                        })).await?;
                        assert_eq!(response["success"], true, "{:?}", response["error"]);
                        assert!(response["data"]["width"].as_u64().is_some_and(|width| width > 0 && width <= 160));
                    }
                }
            }
            agents.disconnect(device);
            Ok::<_, anyhow::Error>(())
        }).await;
        client.abort();
        server.abort();
        result?
    }

    #[tokio::test]
    async fn native_provider_tools_keep_the_shared_allowlist_and_result_contract() -> Result<()> {
        let profile: crate::Config = serde_json::from_str(include_str!(
            "../scripts/installer/rust-shared-external.json"
        ))?;
        let config = external::Config {
            enabled: crate::native_external::NAMES
                .into_iter()
                .map(str::to_owned)
                .collect(),
            ..Default::default()
        };
        let host = Arc::new(external::Host::new(&config, &[]));
        let names = profile.gateway.external_tool_allowlist();
        let catalog = external_tools(&host, names).await;
        assert_eq!(catalog.len(), 35);
        assert_eq!(
            catalog
                .iter()
                .filter(|tool| tool.name.starts_with("github-mcp."))
                .count(),
            22
        );
        assert!(
            !catalog
                .iter()
                .any(|tool| tool.name == "github-mcp.push_files")
        );
        assert!(
            catalog
                .iter()
                .all(|tool| names.contains(tool.name.as_ref()))
        );
        assert_eq!(
            external_tools(&host, &BTreeSet::from(["fetch-mcp.fetch".into()]))
                .await
                .len(),
            1
        );
        let context = external_tools(&host, &BTreeSet::from(["context7.query-docs".into()])).await;
        assert_eq!(context.len(), 1);
        assert_eq!(context[0].name, "context7.query-docs");
        assert!(
            context[0].input_schema["properties"]
                .get("version")
                .is_some()
        );
        let result = execute_external(host, json!({"commandId":"test", "toolName":"sequential-thinking.sequentialthinking",
            "arguments":{"thought":"Plan test","thoughtNumber":1,"totalThoughts":1,"nextThoughtNeeded":false}})).await;
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(
            result["data"]["structuredContent"]["thoughtHistoryLength"],
            1
        );
        Ok(())
    }
}
