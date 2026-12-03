use std::{
    collections::BTreeMap,
    env,
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Query, Request, State, WebSocketUpgrade},
    http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rmcp::{
    ErrorData, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
        ToolAnnotations,
    },
    service::{RequestContext, RoleServer},
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    external::{self, MAX_SHARED_TOOLS, SHARED_COMMAND},
    shared_agents::Agents,
    shared_auth::{Auth, Claims, https_origin},
    shared_store::{self, Owner, Store, valid_hex},
    tools::{Access, TOOLS},
};

const SCOPES: [&str; 3] = ["files:read", "files:write", "dev:execute"];

struct Gateway {
    issuer: String,
    resource: String,
    challenge: HeaderValue,
    auth: Auth,
    store: Mutex<Store>,
    agents: Agents,
}

pub async fn run() -> Result<()> {
    let bind = env::var("AGENTBRIDGE_SHARED_LISTEN").unwrap_or_else(|_| "127.0.0.1:5230".into());
    let bind: SocketAddr = bind
        .parse()
        .context("Invalid AGENTBRIDGE_SHARED_LISTEN socket address")?;
    ensure!(
        bind.ip().is_loopback(),
        "Bind the shared Gateway to loopback and use HTTPS ingress"
    );
    let public = env::var("Security__PublicBaseUrl")
        .context("Set Security__PublicBaseUrl to the public HTTPS address")?;
    let public = https_origin(&public)?;
    ensure!(
        public.path() == "/",
        "Public Gateway address must not contain a path"
    );
    let issuer = env::var("Security__OAuth__Authority")
        .context("Set Security__OAuth__Authority to the Auth0 issuer")?;
    let resource = public.join("mcp")?.to_string();
    let audience = env::var("Security__OAuth__Audience").unwrap_or_else(|_| resource.clone());
    ensure!(!audience.trim().is_empty(), "OAuth audience is empty");
    let store_path = env::var_os("SharedGateway__DeviceStorePath")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(shared_store::default_path);
    let challenge = HeaderValue::from_str(&format!(
        "Bearer realm=\"{resource}\", resource_metadata=\"{}\", scope=\"{}\"",
        public.join(".well-known/oauth-protected-resource/mcp")?,
        SCOPES.join(" ")
    ))?;
    let gateway = Arc::new(Gateway {
        auth: Auth::new(&issuer, &audience).await?,
        issuer,
        resource,
        challenge,
        store: Mutex::new(Store::open(&store_path)?),
        agents: Agents::default(),
    });

    let http = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_allowed_hosts([
            public[url::Position::BeforeHost..url::Position::AfterPort].to_owned(),
            "127.0.0.1".into(),
            "localhost".into(),
            "[::1]".into(),
        ])
        .with_allowed_origins(["https://chatgpt.com", "https://chat.openai.com"])
        .with_max_request_body_bytes(1024 * 1024);
    let state = gateway.clone();
    let mcp: StreamableHttpService<Bridge, LocalSessionManager> =
        StreamableHttpService::new(move || Ok(Bridge(state.clone())), Default::default(), http);
    let mcp_route =
        Router::new()
            .route_service("/mcp", mcp)
            .route_layer(middleware::from_fn_with_state(
                gateway.clone(),
                require_oauth,
            ));
    let app = Router::new()
        .route("/healthz", get(health))
        .route("/.well-known/oauth-protected-resource", get(metadata))
        .route("/.well-known/oauth-protected-resource/mcp", get(metadata))
        .route("/api/pairing/start", post(start_pairing))
        .route("/api/pairing/confirm", post(confirm_pairing))
        .route(
            "/api/pairing/self",
            get(device_status).delete(revoke_device),
        )
        .route("/hubs/agent", get(connect_agent))
        .layer(DefaultBodyLimit::max(4096))
        .with_state(gateway)
        .merge(mcp_route);
    let listener = tokio::net::TcpListener::bind(bind).await?;
    eprintln!(
        "AgentBridge Rust Shared Gateway listening on http://{}",
        listener.local_addr()?
    );
    axum::serve(listener, app).await?;
    Ok(())
}

async fn health() -> Json<Value> {
    Json(
        json!({"status":"ok","service":"AgentBridge.Gateway","contractVersion":1,"runtime":"rust","mode":"shared"}),
    )
}

async fn metadata(State(gateway): State<Arc<Gateway>>) -> Json<Value> {
    Json(
        json!({"resource":gateway.resource,"authorization_servers":[gateway.issuer],"scopes_supported":SCOPES}),
    )
}

async fn require_oauth(
    State(gateway): State<Arc<Gateway>>,
    mut request: Request,
    next: Next,
) -> Response {
    if let Some(token) = bearer(request.headers())
        && let Ok(claims) = gateway.auth.verify(token).await
        && claims.owner().is_some()
    {
        request.headers_mut().remove(header::AUTHORIZATION);
        request.extensions_mut().insert(claims);
        return next.run(request).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, gateway.challenge.clone())],
    )
        .into_response()
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let (scheme, token) = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("Bearer")
        .then_some(token.trim())
        .filter(|token| !token.is_empty())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairingStart {
    device_name: String,
    device_token: String,
}

async fn start_pairing(
    State(gateway): State<Arc<Gateway>>,
    Json(request): Json<PairingStart>,
) -> Response {
    let name = request.device_name.trim();
    let token = Zeroizing::new(request.device_token);
    if name.is_empty()
        || name.chars().count() > 128
        || name.chars().any(char::is_control)
        || !valid_hex(&token, 64)
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let mut store = gateway.store.lock().unwrap();
    if !store.permit_pairing_request() {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    match store.start(name, &token) {
        Some((code, device_id)) => {
            let expires = chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
                + chrono::TimeDelta::minutes(5);
            Json(json!({"code":code,"deviceId":device_id,"expiresAt":expires.to_rfc3339()}))
                .into_response()
        }
        None => StatusCode::TOO_MANY_REQUESTS.into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairingConfirm {
    device_id: String,
    code: String,
    confirmation_code: String,
    device_token: String,
}

async fn confirm_pairing(
    State(gateway): State<Arc<Gateway>>,
    Json(request): Json<PairingConfirm>,
) -> StatusCode {
    let token = Zeroizing::new(request.device_token);
    if !device_id_valid(&request.device_id)
        || !valid_hex(&request.code, 16)
        || !valid_hex(&request.confirmation_code, 16)
        || !valid_hex(&token, 64)
    {
        return StatusCode::BAD_REQUEST;
    }
    let mut store = gateway.store.lock().unwrap();
    if !store.permit_pairing_request() {
        return StatusCode::TOO_MANY_REQUESTS;
    }
    match store.confirm(
        &request.device_id,
        &request.code,
        &request.confirmation_code,
        &token,
    ) {
        Ok(true) => StatusCode::NO_CONTENT,
        Ok(false) => StatusCode::NOT_FOUND,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceQuery {
    device_id: String,
}

fn device_id_valid(device_id: &str) -> bool {
    device_id
        .strip_prefix("device-")
        .is_some_and(|hex| valid_hex(hex, 32))
}

fn device_token(headers: &HeaderMap, device_id: &str) -> Option<Zeroizing<String>> {
    let token = bearer(headers)?;
    (device_id_valid(device_id) && valid_hex(token, 64)).then(|| Zeroizing::new(token.to_owned()))
}

async fn device_status(
    State(gateway): State<Arc<Gateway>>,
    Query(device): Query<DeviceQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(token) = device_token(&headers, &device.device_id) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !gateway
        .store
        .lock()
        .unwrap()
        .authenticates(&device.device_id, &token)
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"online":gateway.agents.online(&device.device_id)})).into_response()
}

async fn revoke_device(
    State(gateway): State<Arc<Gateway>>,
    Query(device): Query<DeviceQuery>,
    headers: HeaderMap,
) -> StatusCode {
    let Some(token) = device_token(&headers, &device.device_id) else {
        return StatusCode::UNAUTHORIZED;
    };
    match gateway
        .store
        .lock()
        .unwrap()
        .revoke_self(&device.device_id, &token)
    {
        Ok(true) => {
            gateway.agents.disconnect(&device.device_id);
            StatusCode::NO_CONTENT
        }
        Ok(false) => StatusCode::UNAUTHORIZED,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn connect_agent(
    State(gateway): State<Arc<Gateway>>,
    Query(device): Query<DeviceQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let id = device.device_id;
    let Some(token) = device_token(&headers, &id) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !gateway.store.lock().unwrap().authenticates(&id, &token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.max_message_size(10 * 1024 * 1024)
        .max_frame_size(10 * 1024 * 1024)
        .on_upgrade(move |socket| async move {
            let _ = gateway
                .agents
                .run(socket, id.clone(), || {
                    gateway.store.lock().unwrap().authenticates(&id, &token)
                })
                .await;
        })
}

#[derive(Clone)]
struct Bridge(Arc<Gateway>);

const DEVICE_TOOLS: [(&str, &str, Option<&str>); 5] = [
    (
        "device_pair",
        "Claims a Windows pairing code. Return the confirmation code for entry on the Windows computer.",
        Some("code"),
    ),
    (
        "device_list",
        "Lists Windows devices paired to your account and their online status.",
        None,
    ),
    (
        "device_status",
        "Get the online status of a Windows device paired to your account.",
        Some("deviceId"),
    ),
    (
        "device_set_default",
        "Selects a paired Windows device for tool calls that omit deviceId.",
        Some("pairedDeviceId"),
    ),
    (
        "device_unpair",
        "Revokes a Windows device and its credential.",
        Some("pairedDeviceId"),
    ),
];

impl ServerHandler for Bridge {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new("AgentBridge Rust Shared", env!("CARGO_PKG_VERSION")),
        )
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let native = TOOLS.iter().map(|tool| {
            let mut schema = tool.schema();
            schema
                .get_mut("properties")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert(
                    "deviceId".into(),
                    json!({"type":"string","description":"Optional paired Windows device ID."}),
                );
            Tool::new(tool.name, tool.description, schema).with_annotations(
                ToolAnnotations::new()
                    .read_only(tool.access.read_only())
                    .destructive(
                        matches!(tool.access, Access::Write | Access::DevWrite)
                            || matches!(tool.name, "window_close" | "process_kill" | "app_close"),
                    )
                    .open_world(tool.open_world()),
            )
        });
        let devices = DEVICE_TOOLS.iter().map(|&(name, description, argument)| {
            let schema = match argument {
                Some("deviceId") => json!({"type":"object","properties":{"deviceId":{"type":"string"}},"additionalProperties":false}),
                Some(key) => json!({"type":"object","properties":{(key):{"type":"string"}},"required":[key],"additionalProperties":false}),
                None => json!({"type":"object","properties":{},"additionalProperties":false}),
            };
            Tool::new(name, description, schema.as_object().unwrap().clone())
                .with_annotations(ToolAnnotations::new().read_only(matches!(name, "device_list" | "device_status"))
                    .destructive(name == "device_unpair").open_world(false))
        });
        let mut tools: Vec<_> = devices.chain(native).collect();
        if let Some(owner) = claims(&context)
            .filter(|claims| claims.allows("dev:execute"))
            .and_then(Claims::owner)
        {
            tools.extend(self.external_tools(&owner));
        }
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let Some((claims, owner)) =
            claims(&context).and_then(|claims| claims.owner().map(|owner| (claims, owner)))
        else {
            return Ok(error(
                "FORBIDDEN",
                "Sign in with the account that paired this device.",
            )
            .into());
        };
        let mut args = request.arguments.unwrap_or_default();
        if request.name == "device_status" {
            if args.get("deviceId").is_some_and(|value| !value.is_string()) {
                return Ok(error("INVALID_REQUEST", "deviceId must be a string.").into());
            }
            let result = match self.select(&owner, args.get("deviceId").and_then(Value::as_str)) {
                Ok(id) => success(json!({"deviceId":id,"online":self.0.agents.online(&id)})),
                Err((code, message)) => error(code, message),
            };
            return Ok(result.into());
        }
        if DEVICE_TOOLS.iter().any(|entry| entry.0 == request.name) {
            if !claims.allows("dev:execute") {
                return Ok(error("FORBIDDEN", "Access denied. Required scope: dev:execute").into());
            }
            return Ok(self.device_call(&owner, &request.name, &args).into());
        }
        let Some(tool) = TOOLS.iter().find(|tool| tool.name == request.name) else {
            if external::is_shared_name(&request.name) {
                if !claims.allows("dev:execute") {
                    return Ok(
                        error("FORBIDDEN", "Access denied. Required scope: dev:execute").into(),
                    );
                }
                return Ok(self
                    .call_external(&owner, &request.name, args, &context)
                    .await
                    .into());
            }
            return Ok(error(
                "UNKNOWN_TOOL",
                "This tool is unavailable on AgentBridge Rust Shared.",
            )
            .into());
        };
        let scope = match tool.access {
            Access::Read => "files:read",
            Access::Write => "files:write",
            Access::DesktopRead | Access::DesktopWrite | Access::DevRead | Access::DevWrite => {
                "dev:execute"
            }
        };
        if !claims.allows(scope) {
            return Ok(error(
                "FORBIDDEN",
                format!("Access denied. Required scope: {scope}"),
            )
            .into());
        }
        let requested = args.remove("deviceId");
        if requested.as_ref().is_some_and(|value| !value.is_string()) {
            return Ok(error("INVALID_REQUEST", "deviceId must be a string.").into());
        }
        if let Err(failure) = tool.validate_local(&args) {
            return Ok(CallToolResult::structured_error(json!(failure)).into());
        }
        let id = match self.select(&owner, requested.as_ref().and_then(Value::as_str)) {
            Ok(id) => id,
            Err((code, message)) => return Ok(error(code, message).into()),
        };
        if tool.name == "screen_double_click" {
            args.insert("clickCount".into(), json!(2));
        }
        if tool.name == "screen_right_click" {
            args.insert("button".into(), json!("right"));
        }
        args.insert("commandId".into(), json!(Uuid::new_v4().to_string()));
        args.insert("commandType".into(), json!(tool.command));
        args.insert("deviceId".into(), json!(&id));
        let result = tokio::select! {
            _ = context.ct.cancelled() => error("COMMAND_CANCELLED","MCP client cancelled the call."),
            result = self.0.agents.invoke(&id, Value::Object(args)) => match result {
                Ok(response) if response["success"] == true => success(response["data"].clone()),
                Ok(response) => CallToolResult::structured_error(response.get("error").cloned().unwrap_or_default()),
                Err(error_value) => error("DEVICE_UNAVAILABLE",error_value.to_string()),
            },
        };
        Ok(result.into())
    }
}

fn claims(context: &RequestContext<RoleServer>) -> Option<&Claims> {
    context
        .extensions
        .get::<Parts>()?
        .extensions
        .get::<Claims>()
}

impl Bridge {
    fn external_tools(&self, owner: &Owner) -> Vec<Tool> {
        if let Ok(id) = self.select(owner, None) {
            return self.0.agents.external_tools(&id);
        }
        let store = self.0.store.lock().unwrap();
        let mut tools = BTreeMap::new();
        for device in store.devices(owner) {
            for tool in self.0.agents.external_tools(&device.device_id) {
                tools.entry(tool.name.clone()).or_insert(tool);
                if tools.len() >= MAX_SHARED_TOOLS {
                    return tools.into_values().collect();
                }
            }
        }
        tools.into_values().collect()
    }

    async fn call_external(
        &self,
        owner: &Owner,
        name: &str,
        mut args: Map<String, Value>,
        context: &RequestContext<RoleServer>,
    ) -> CallToolResult {
        let requested = args.remove("deviceId");
        if requested.as_ref().is_some_and(|value| !value.is_string()) {
            return error("INVALID_REQUEST", "deviceId must be a string.");
        }
        let id = match self.select(owner, requested.as_ref().and_then(Value::as_str)) {
            Ok(id) => id,
            Err((code, message)) => return error(code, message),
        };
        let command = json!({
            "commandId":Uuid::new_v4().to_string(),
            "commandType":SHARED_COMMAND,
            "deviceId":id,
            "toolName":name,
            "arguments":args,
        });
        tokio::select! {
            _ = context.ct.cancelled() => error("COMMAND_CANCELLED", "MCP client cancelled the call."),
            result = self.0.agents.invoke(&id, command) => match result {
                Ok(mut response) if response["success"] == true => {
                    serde_json::from_value(response["data"].take()).unwrap_or_else(|_| {
                        error("INVALID_AGENT_RESULT", "The Windows Agent returned an invalid external tool result.")
                    })
                }
                Ok(mut response) => CallToolResult::structured_error(response["error"].take()),
                Err(error_value) => error("DEVICE_UNAVAILABLE", error_value.to_string()),
            },
        }
    }

    fn device_call(&self, owner: &Owner, tool: &str, args: &Map<String, Value>) -> CallToolResult {
        let mut store = self.0.store.lock().unwrap();
        match tool {
            "device_list" => {
                let preferred = store.preferred(owner);
                let devices = store
                    .devices(owner)
                    .map(|device| {
                        json!({
                            "deviceId":device.device_id,"name":device.device_name,
                            "online":self.0.agents.online(&device.device_id),
                            "isDefault":preferred == Some(device.device_id.as_str()),
                        })
                    })
                    .collect::<Vec<_>>();
                CallToolResult::success(vec![ContentBlock::text(json!(devices).to_string())])
            }
            "device_pair" => {
                let confirmation = args
                    .get("code")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|code| valid_hex(code, 16))
                    .and_then(|code| store.claim(owner, code));
                match confirmation {
                    Some(code) => message(format!(
                        "Enter this confirmation code in AgentBridge Desktop: {code}"
                    )),
                    None => error(
                        "PAIRING_UNAVAILABLE",
                        "The code is unavailable. Generate a fresh code on the Windows device.",
                    ),
                }
            }
            "device_set_default" | "device_unpair" => {
                let Some(id) = args.get("pairedDeviceId").and_then(Value::as_str) else {
                    return error("INVALID_REQUEST", "pairedDeviceId is required.");
                };
                let unpair = tool == "device_unpair";
                let outcome = if unpair {
                    store.revoke(owner, id)
                } else {
                    store.set_preferred(owner, id)
                };
                match outcome {
                    Ok(true) if unpair => {
                        self.0.agents.disconnect(id);
                        message("Windows device unpaired.")
                    }
                    Ok(true) => message("Default Windows device updated."),
                    Ok(false) => error(
                        "DEVICE_NOT_FOUND",
                        "No device with that ID is paired to this account.",
                    ),
                    Err(_) => error("INTERNAL_ERROR", "The device store could not be updated."),
                }
            }
            _ => error("UNKNOWN_TOOL", "Unknown device tool."),
        }
    }

    fn select(
        &self,
        owner: &Owner,
        requested: Option<&str>,
    ) -> Result<String, (&'static str, &'static str)> {
        let store = self.0.store.lock().unwrap();
        let devices = store.devices(owner);
        if let Some(id) = requested
            .map(str::trim)
            .filter(|id| !id.is_empty() && !id.eq_ignore_ascii_case("default"))
        {
            if !devices.into_iter().any(|device| device.device_id == id) {
                return Err((
                    "DEVICE_NOT_FOUND",
                    "No device with that ID is paired to this account.",
                ));
            }
            return Ok(id.to_owned());
        }
        let preferred = store.preferred(owner);
        if let Some(id) = preferred.filter(|id| self.0.agents.online(id)) {
            return Ok(id.to_owned());
        }
        let mut active = devices.filter(|device| self.0.agents.online(&device.device_id));
        match (active.next(), active.next()) {
            (None, _) => Err(("NO_ACTIVE_DEVICE", "No paired Windows Agent is online.")),
            (Some(device), None) => Ok(device.device_id.clone()),
            _ if preferred.is_some() => Err((
                "PREFERRED_DEVICE_OFFLINE",
                "The default device is offline. Select another paired device.",
            )),
            _ => Err((
                "MULTIPLE_ACTIVE_DEVICES",
                "Select a Windows device with deviceId or device_set_default.",
            )),
        }
    }
}

fn success(mut data: Value) -> CallToolResult {
    let image = data
        .as_object_mut()
        .and_then(|object| object.remove("pngBase64"));
    let mut result = CallToolResult::structured(data);
    if let Some(Value::String(image)) = image {
        result.content.push(ContentBlock::image(image, "image/png"));
    }
    result
}

fn message(text: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(text)])
}

fn error(code: &str, text: impl Into<String>) -> CallToolResult {
    let text = text.into();
    let mut result = CallToolResult::structured_error(json!({"code":code,"message":text}));
    result.content = vec![ContentBlock::text(format!("Error [{code}]: {text}"))];
    result
}
