use std::{collections::BTreeSet, env, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use rmcp::model::{CallToolRequestParams, CallToolResponse, Tool};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{net::TcpStream, task::JoinSet, time};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{
        Message, client::IntoClientRequest, http::header::AUTHORIZATION, protocol::WebSocketConfig,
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
    mut agent: Agent,
    external: Arc<external::Host>,
    config: Config,
    override_url: Option<String>,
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

    let explicit_token = env::var(&token_variable)
        .ok()
        .filter(|token| !token.trim().is_empty());
    let using_pairing = explicit_token.is_none() && profile.is_some();
    let token = explicit_token
        .or_else(|| profile.as_ref().map(|profile| profile.device_token.clone()))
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
        ensure!(token.is_some(), "Set a device token using {token_variable}");
    }

    url.set_scheme(protocol)
        .map_err(|_| anyhow::anyhow!("Invalid Gateway protocol"))?;
    let base = url.path().trim_end_matches('/');
    url.set_path(&format!("{base}/hubs/agent"));
    url.query_pairs_mut()
        .append_pair("deviceId", &device)
        .append_pair("displayName", &name)
        .append_pair("platform", "windows");

    let authorization = token
        .map(|token| -> Result<_> {
            let mut header = zeroize::Zeroizing::new(format!("Bearer {}", &*token))
                .parse::<tokio_tungstenite::tungstenite::http::HeaderValue>()
                .map_err(|_| anyhow::anyhow!("Device token cannot be sent in an HTTP header"))?;
            header.set_sensitive(true);
            Ok(header)
        })
        .transpose()?;

    if using_pairing {
        agent.enable_fixed_drives(drive_cache_path());
    }
    let agent = Arc::new(agent);

    let mut delay = Duration::from_secs(1);
    let shutdown = tokio::signal::ctrl_c();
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
                &config.external_tool_allowlist,
                &device,
            )
            .await
        };
        tokio::select! {
            result = &mut shutdown => return result.context("Waiting for shutdown"),
            result = connection => {
                if let Err(error) = result {
                    eprintln!("{error}. Retrying in {} s.", delay.as_secs());
                }
            }
        }
        if start.elapsed() >= Duration::from_secs(30) {
            delay = Duration::from_secs(1);
        }
        tokio::select! {
            result = &mut shutdown => return result.context("Waiting for shutdown"),
            () = time::sleep(delay) => {}
        }
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

async fn session(
    mut socket: Socket,
    agent: Arc<Agent>,
    external: Arc<external::Host>,
    allowlist: &BTreeSet<String>,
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
    ensure!(
        handshake.is_object() && handshake.get("error").is_none(),
        "SignalR handshake rejected"
    );
    eprintln!("Connected to Gateway as {device}.");

    let mut ping = time::interval(Duration::from_secs(12));
    let supports_external = handshake["agentBridgeExternalCatalog"] == 1 && !allowlist.is_empty();
    let mut refresh = time::interval(Duration::from_secs(45));
    let mut discovery = JoinSet::new();
    let mut published = Vec::<Tool>::new();
    let mut available = BTreeSet::new();
    let mut last_received = time::Instant::now();
    let mut jobs = JoinSet::<Value>::new();
    loop {
        while let Some(message) = frame(&mut buffer)? {
            match message["type"].as_u64() {
                Some(1) if message["target"] == "ReceiveCommand" => {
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
                    } else if jobs.len() >= 4 {
                        let result = failure(
                            command["commandId"].clone(),
                            ToolError::new("COMMAND_CAPACITY_EXCEEDED", "Agent is busy"),
                        );
                        send_result(&mut socket, result).await?;
                    } else {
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
                            jobs.spawn(async move { execute(agent, command).await });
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
            Some(job) = jobs.join_next() => {
                send_result(&mut socket, job.context("Agent task stopped")?).await?;
            }
            _ = refresh.tick(), if supports_external && discovery.is_empty() => {
                let external = external.clone();
                let allowlist = allowlist.clone();
                discovery.spawn(async move { external_tools(&external, &allowlist).await });
            }
            Some(catalog) = discovery.join_next() => {
                let catalog = catalog.context("External tool discovery stopped")?;
                if catalog != published {
                    send(&mut socket, &json!({"type":1,"target":"UpdateExternalCatalog","arguments":[catalog]})).await?;
                    available = catalog.iter().map(|tool| tool.name.to_string()).collect();
                    published = catalog;
                }
            }
        }
    }
}

async fn external_tools(external: &external::Host, allowlist: &BTreeSet<String>) -> Vec<Tool> {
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

async fn execute(agent: Arc<Agent>, command: Value) -> Value {
    let id = command["commandId"].clone();
    let result: ToolResult = match TOOLS
        .iter()
        .find(|tool| command["commandType"] == tool.command)
    {
        Some(tool) => agent.execute(tool, command).await,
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
