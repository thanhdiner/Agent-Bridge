use std::{
    collections::BTreeMap,
    env,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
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
    shared_agents::{Agents, same_tool_contract},
    shared_auth::{Auth, Claims, RETRY_INTERVAL, SigningKeysUnavailable, https_origin},
    shared_store::{self, DeviceAccess, Owner, Role, Store, valid_hex},
    tools::{Access, TOOLS},
};

const SCOPES: [&str; 3] = ["files:read", "files:write", "dev:execute"];
#[path = "shared_images.rs"]
mod images;
#[path="shared_trust.rs"]
mod trust;
#[path = "shared_pin.rs"]
mod pin;
#[cfg(feature = "dev-execution")]
#[path = "execution_cancel.rs"]
mod batch_cancel;

pub(crate) fn pin_ipc(cmd: &str) -> Result<Value> {
    pin::Service::ipc_call(cmd)
}

struct Gateway {
    images: Option<images::Cache>,
    issuer: String,
    resource: String,
    challenge: HeaderValue,
    auth: Option<Auth>,
    store: Mutex<Store>,
    agents: Agents,
    setup_read_only: bool,
    setup_access: std::path::PathBuf,
}

const DESKTOP_ONLY: &[&str] = &[
    "device_list",
    "device_status",
    "window_list",
    "wait_for",
    "window_focus",
    "screen_screenshot",
    "window_screenshot",
    "screen_click",
    "screen_double_click",
    "screen_right_click",
    "window_click",
    "screen_scroll",
    "session_begin",
    "session_end",
    "mouse_move",
    "ui_tree",
    "ui_find",
    "ui_click",
    "ui_set_value",
    "window_resize",
    "mouse_down",
    "mouse_up",
    "key_down",
    "key_up",
    "hold_extend",
    "release_all",
    "screen_drag",
    "window_drag",
    "ui_type_text",
    "ui_hotkey",
];

// Separate opt-in for a single desktop preset. Never derive permissions from a prefix.
const OWNER_DEV: &[&str] = &[
    "clipboard_read",
    "clipboard_write",
    "fs_read",
    "fs_read_range",
    "fs_batch_read",
    "fs_stat",
    "fs_batch_stat",
    "fs_list",
    "fs_tree",
    "fs_search",
    "fs_search_context",
    "fs_write",
    "fs_patch",
    "fs_batch_patch",
    "fs_mkdir",
    "fs_delete",
    "fs_rmdir",
    "fs_copy",
    "fs_move",
    "file_dialog_set_path",
    "powershell_exec",
    "powershell_exec_visible",
    "powershell_start",
    "powershell_status",
    "powershell_cancel",
];

pub(crate) fn preset_allows(name: &str, development: bool) -> bool {
    DESKTOP_ONLY.contains(&name) || (development && OWNER_DEV.contains(&name))
}

fn execution_enabled(store_file: &std::path::Path) -> bool {
    cfg!(feature = "dev-execution") && store_file.with_file_name("execution.dev").is_file()
}

// The notice describes a preset, never grants it. Only static text enters the PIN HTML.
pub(crate) fn preset_notice(development: bool, store_file: &std::path::Path) -> String {
    preset_rights(development, development && execution_enabled(store_file))
}

fn preset_rights(development: bool, batch: bool) -> String {
    let desktop = DESKTOP_ONLY.len();
    if !development {
        return format!("{desktop} công cụ để xem và điều khiển desktop.");
    }
    let count = desktop + OWNER_DEV.len() + usize::from(batch);
    let mut notice = format!(
        "{count} công cụ để xem và điều khiển desktop, đọc và ghi văn bản clipboard có bảo vệ, đọc, ghi, xóa tệp và chạy PowerShell với quyền người dùng Windows."
    );
    if batch {
        notice.push_str(" Trong đó, execute chạy nhiều bước trong một yêu cầu. Mỗi bước vẫn phải có quyền. Duyệt lô nhạy cảm trên client MCP trừ khi chủ máy đã cấp trước đúng quyền.");
    }
    notice
}

impl Gateway {
    fn development_enabled(&self, id: &str) -> bool {
        if !device_id_valid(id) {
            return false;
        }
        let marker = self.setup_access.with_file_name(format!("{id}.owner-dev"));
        self.desktop_only(id)
            && self
                .setup_access
                .with_file_name(format!("{id}.desktop-only"))
                .is_file()
            && (!self.setup_read_only || self.full_access_device().as_deref() == Some(id))
            && std::fs::symlink_metadata(&marker)
                .is_ok_and(|m| m.is_file() && m.len() == id.len() as u64)
            && std::fs::read(marker).is_ok_and(|bytes| bytes == id.as_bytes())
    }

    // A local operator can toggle the preset without rewriting the pairing store.
    fn desktop_only(&self, id: &str) -> bool {
        device_id_valid(id)
            && self
                .setup_access
                .with_file_name(format!("{id}.desktop-only"))
                .try_exists()
                .unwrap_or(true)
    }

    fn restricted_owner(&self, owner: &Owner, id: &str) -> bool {
        self.desktop_only(id)
            && self
                .store
                .lock()
                .unwrap()
                .access(owner, id)
                .is_some_and(|access| access.is_owner())
    }

    fn full_access_device(&self) -> Option<String> {
        self.setup_read_only
            .then(|| crate::setup::full_access_device(&self.setup_access))
            .flatten()
    }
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
    let pin_only = env::var("AGENTBRIDGE_PIN_ONLY").as_deref() == Ok("1");
    let issuer = if pin_only {
        ensure!(env::var("AGENTBRIDGE_PIN_DEVICE").is_ok(), "Missing local PIN device");
        public.origin().ascii_serialization()
    } else {
        env::var("Security__OAuth__Authority")
            .context("Set Security__OAuth__Authority to the Auth0 issuer")?
    };
    let resource = public.join("mcp")?.to_string();
    let audience = env::var("Security__OAuth__Audience").unwrap_or_else(|_| resource.clone());
    ensure!(!audience.trim().is_empty(), "OAuth audience is empty");
    let store_path = env::var_os("SharedGateway__DeviceStorePath")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(shared_store::default_path);
    let setup_read_only = env::var("AGENTBRIDGE_SETUP_READ_ONLY").as_deref() == Ok("1");
    ensure!(!pin_only || !setup_read_only, "Conflicting setup modes");
    let challenge = oauth_challenge(&public, &resource, setup_read_only)?;
    let store = Store::open(&store_path)?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let gateway = Arc::new(Gateway {
        images: if env::var("AGENTBRIDGE_GEMINI_SCREENSHOT_URLS").as_deref() == Ok("1") {
            match env::var("AGENTBRIDGE_GEMINI_IMAGE_ORIGIN") {
                Ok(origin) => images::Cache::dedicated(&origin).ok(),
                Err(env::VarError::NotPresent) => Some(images::Cache::new(&public)),
                Err(_) => None,
            }
        } else {
            None
        },
        auth: if pin_only { None } else { Some(Auth::new(&issuer, &audience).await?) },
        issuer,
        resource,
        challenge,
        store: Mutex::new(store),
        agents: Agents::default(),
        setup_read_only,
        setup_access: store_path.with_file_name(crate::setup::FULL_ACCESS_FILE),
    });

    let mut app = app(gateway.clone(), &public);
    if let Ok(id) = env::var("AGENTBRIDGE_PIN_DEVICE") {
        // Optional PIN setup must never prevent the original Auth0 endpoint from starting.
        match pin::Service::open(gateway, &public, &id).and_then(|s| {
            s.panel()?;
            Ok(s.routes(&public))
        }) {
            Ok(routes) => app = app.merge(routes),
            Err(error) if pin_only => return Err(error.context("Local PIN service unavailable")),
            Err(_) => eprintln!(
                "PIN OAuth disabled: check pairing, local approval, DPAPI and interactive desktop"
            ),
        }
    }
    if let Some(path) = env::var_os("AGENTBRIDGE_SHARED_READY_FILE") {
        let token = env::var("AGENTBRIDGE_SHARED_READY_TOKEN")?;
        std::fs::write(path, token)?;
    }
    eprintln!(
        "AgentBridge Rust Shared Gateway listening on http://{}",
        listener.local_addr()?
    );
    let app = app.layer(middleware::from_fn(crate::http_limits::gzip));
    if env::var("AGENTBRIDGE_HTTP_LIMITS").as_deref()==Ok("1"){
        axum::serve(crate::http_limits::Limited::new(listener),app).await?;
    } else {
        axum::serve(listener, app).await?;
    }
    Ok(())
}

fn oauth_challenge(
    public: &url::Url,
    resource: &str,
    setup_read_only: bool,
) -> Result<HeaderValue> {
    let scopes = if setup_read_only {
        crate::setup::FULL_SCOPES
    } else {
        &SCOPES
    };
    Ok(HeaderValue::from_str(&format!(
        "Bearer realm=\"{resource}\", resource_metadata=\"{}\", scope=\"{}\"",
        public.join(".well-known/oauth-protected-resource/mcp")?,
        scopes.join(" ")
    ))?)
}

fn mcp_service(
    gateway: Arc<Gateway>,
    public: &url::Url,
) -> StreamableHttpService<Bridge, LocalSessionManager> {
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
    StreamableHttpService::new(
        move || Ok(Bridge(gateway.clone())),
        Default::default(),
        http,
    )
}
fn app(gateway: Arc<Gateway>, public: &url::Url) -> Router {
    let mcp = mcp_service(gateway.clone(), public);
    let mcp_route =
        Router::new()
            .route_service("/mcp", mcp)
            .route_layer(middleware::from_fn_with_state(
                gateway.clone(),
                require_oauth,
            ));
    let mut routes = Router::new();
    if gateway.images.is_some() {
        routes = routes.route("/capture/{token}", get(images::fetch));
    }
    let routes = routes.route("/healthz", get(health))
        .route(
            "/api/pairing/self",
            get(device_status).delete(revoke_device),
        )
        .route("/api/pairing/catalog", get(device_catalog))
        .route("/hubs/agent", get(connect_agent));
    if gateway.auth.is_none() {
        return routes.layer(DefaultBodyLimit::max(4096)).with_state(gateway);
    }
    routes
        .route("/.well-known/oauth-protected-resource", get(metadata))
        .route("/.well-known/oauth-protected-resource/mcp", get(metadata))
        .route("/api/pairing/start", post(start_pairing))
        .route("/api/pairing/confirm", post(confirm_pairing))
        .layer(DefaultBodyLimit::max(4096))
        .with_state(gateway)
        .merge(mcp_route)
}

async fn health() -> Json<Value> {
    Json(
        json!({"status":"ok","service":"AgentBridge.Gateway","contractVersion":1,"runtime":"rust","mode":"shared"}),
    )
}

async fn metadata(State(gateway): State<Arc<Gateway>>) -> Json<Value> {
    let scopes: &[&str] = if gateway.setup_read_only {
        crate::setup::FULL_SCOPES
    } else {
        &SCOPES
    };
    Json(
        json!({"resource":gateway.resource,"authorization_servers":[gateway.issuer],"scopes_supported":scopes}),
    )
}

async fn require_oauth(
    State(gateway): State<Arc<Gateway>>,
    mut request: Request,
    next: Next,
) -> Response {
    let mut response = if let Some(token) = bearer(request.headers()) {
        let Some(auth) = &gateway.auth else { return StatusCode::NOT_FOUND.into_response() };
        match auth.verify(token).await {
            Ok(mut claims) if claims.owner().is_some() => {
                claims.capture_session = crate::tools::sha256(token.as_bytes());
                request.headers_mut().remove(header::AUTHORIZATION);
                request.extensions_mut().insert(claims);
                #[cfg(feature = "dev-execution")]
                { batch_cancel::forward(&gateway, request, next).await }
                #[cfg(not(feature = "dev-execution"))]
                next.run(request).await
            }
            Ok(_) => invalid_bearer(&gateway, "non_user_token"),
            Err(error) if error.is::<SigningKeysUnavailable>() => {
                log_access("signing_keys_unavailable");
                let retry_after = HeaderValue::from(RETRY_INTERVAL.as_secs());
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(header::RETRY_AFTER, retry_after)],
                )
                    .into_response()
            }
            Err(error) => {
                use jsonwebtoken::errors::ErrorKind;
                let reason = match error
                    .downcast_ref::<jsonwebtoken::errors::Error>()
                    .map(jsonwebtoken::errors::Error::kind)
                {
                    Some(ErrorKind::ExpiredSignature) => "expired_token",
                    Some(ErrorKind::InvalidIssuer) => "invalid_issuer",
                    Some(ErrorKind::InvalidAudience) => "invalid_audience",
                    _ => "invalid_token",
                };
                invalid_bearer(&gateway, reason)
            }
        }
    } else {
        log_access("missing_bearer");
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, gateway.challenge.clone())],
        )
            .into_response()
    };
    // The list and tool results depend on the caller's account and current agent connection.
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.append(header::VARY, HeaderValue::from_static("Authorization"));
    response
}

fn invalid_bearer(gateway: &Gateway, reason: &'static str) -> Response {
    log_access(reason);
    let mut challenge = gateway.challenge.as_bytes().to_vec();
    challenge.extend_from_slice(b", error=\"invalid_token\"");
    let challenge = HeaderValue::from_bytes(&challenge).expect("validated OAuth challenge");
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, challenge)],
    )
        .into_response()
}

fn log_access(reason: &'static str) {
    // Fixed, internal reason codes only. Never record subjects, headers or credentials.
    static LAST_LOG: Mutex<BTreeMap<&'static str, Instant>> = Mutex::new(BTreeMap::new());
    let mut last = LAST_LOG.lock().unwrap();
    if last
        .get(reason)
        .is_none_or(|time| time.elapsed() >= Duration::from_secs(60))
    {
        last.insert(reason, Instant::now());
        drop(last);
        eprintln!("Shared Gateway access: {reason}");
    }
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

pub(crate) fn device_id_valid(device_id: &str) -> bool {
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
    let account = {
        let store = gateway.store.lock().unwrap();
        let Some(paired) = store.authenticated_device(&device.device_id, &token) else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        json!({
            "issuer": paired.owner.issuer,
            "subject": paired.owner.subject,
            "email": paired.owner_email,
        })
    };
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "online": gateway.agents.online(&device.device_id),
            "account": account,
        })),
    )
        .into_response()
}

async fn device_catalog(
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
    let (online, mut external) = gateway.agents.catalog(&device.device_id);
    let mut built_in: Vec<_> = built_in_tool_names().collect();
    if gateway.desktop_only(&device.device_id) {
        let development = gateway.development_enabled(&device.device_id);
        built_in.retain(|name| preset_allows(name, development));
        external.clear();
    }
    if gateway.setup_read_only && gateway.full_access_device().as_deref() != Some(&device.device_id)
    {
        built_in.retain(|name| *name == "fs_read");
        external.clear();
    }
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"online":online, "builtIn":built_in, "external":external})),
    )
        .into_response()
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
        return (
            StatusCode::UNAUTHORIZED,
            [
                ("agentbridge-agent-route", "1"),
                ("cache-control", "no-store"),
            ],
        )
            .into_response();
    };
    if !gateway.store.lock().unwrap().authenticates(&id, &token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.max_message_size(10 * 1024 * 1024)
        .max_frame_size(10 * 1024 * 1024)
        .on_upgrade(move |socket| async move {
            if let Err(error) = gateway
                .agents
                .run(socket, id.clone(), || {
                    gateway.store.lock().unwrap().authenticates(&id, &token)
                })
                .await
            {
                eprintln!("Windows Agent session ended ({id}): {error:#}");
            }
        })
}

#[derive(Clone)]
struct Bridge(Arc<Gateway>);

const DEVICE_TOOLS: [(&str, &str, Option<&str>); 5] = [
    (
        "device_pair",
        "Claim code. Return confirmation for entry on Windows.",
        Some("code"),
    ),
    (
        "device_list",
        "List owned/shared devices and online state.",
        None,
    ),
    (
        "device_status",
        "Check one paired device. Omit ID for default.",
        Some("deviceId"),
    ),
    (
        "device_set_default",
        "Set default device for calls without deviceId.",
        Some("pairedDeviceId"),
    ),
    (
        "device_unpair",
        "Unpair device and revoke credential.",
        Some("pairedDeviceId"),
    ),
];

const ACCESS_TOOLS: [(&str, &str, &[&str]); 5] = [
    (
        "device_access_invite",
        "Owner: create one-time invite. Send privately to intended recipient.",
        &["deviceId", "role"],
    ),
    (
        "device_access_claim",
        "Recipient: claim invite. Privately return ID and confirmation code to inviting owner.",
        &["inviteCode"],
    ),
    (
        "device_access_confirm",
        "Owner: verify claimant and approve with privately received code.",
        &["inviteId", "confirmationCode"],
    ),
    (
        "device_access_list",
        "Owner: check grants and pending claimants before approval.",
        &["deviceId"],
    ),
    (
        "device_access_revoke",
        "Owner: revoke one grant. Device stays paired.",
        &["deviceId", "grantId"],
    ),
];

fn scope_for(access: Access) -> &'static str {
    match access {
        Access::Read => "files:read",
        Access::Write => "files:write",
        _ => "dev:execute",
    }
}

pub fn built_in_tool_names() -> impl Iterator<Item = &'static str> {
    DEVICE_TOOLS
        .iter()
        .map(|tool| tool.0)
        .chain(ACCESS_TOOLS.iter().map(|tool| tool.0))
        .chain(TOOLS.iter().map(|tool| tool.name))
}

#[cfg(feature = "dev-live-preview")]
const PREVIEW: &str = "ui://agentbridge-dev/window-preview-v1.html";
#[cfg(feature = "dev-live-preview")]
const PREVIEW_MIME: &str = "text/html;profile=mcp-app";

impl ServerHandler for Bridge {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder().enable_tools();
        #[cfg(feature = "dev-live-preview")]
        let capabilities = capabilities.enable_resources();
        ServerConfig::new(capabilities.build()).with_server_info(Implementation::new(
            "AgentBridge Rust Shared",
            env!("CARGO_PKG_VERSION"),
        ))
    }

    #[cfg(feature = "dev-live-preview")]
    async fn list_resources(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ListResourcesResult, ErrorData> {
        Ok(rmcp::model::ListResourcesResult::with_all_items(vec![
            rmcp::model::Resource::new(PREVIEW, "Window preview").with_mime_type(PREVIEW_MIME),
        ]))
    }

    #[cfg(feature = "dev-live-preview")]
    async fn read_resource(
        &self,
        request: rmcp::model::ReadResourceRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ReadResourceResponse, ErrorData> {
        if request.uri != PREVIEW {
            return Err(ErrorData::resource_not_found("Unknown preview", None));
        }
        Ok(rmcp::model::ReadResourceResult::new(vec![
            rmcp::model::ResourceContents::text(include_str!("window_preview.html"), PREVIEW)
                .with_mime_type(PREVIEW_MIME),
        ])
        .into())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let opts=crate::efficiency::options(&context.meta);
        let claims = claims(&context);
        let owner = claims.and_then(Claims::owner);
        let dev = claims.is_some_and(|claims| claims.allows("dev:execute"));
        let setup = self.0.setup_read_only;
        let full = self.0.full_access_device();
        let (owns, delegated, role, sample) = owner
            .as_ref()
            .map(|owner| {
                let store = self.0.store.lock().unwrap();
                let mut owns = false;
                let mut delegated = false;
                let mut role = None;
                let mut sample = false;
                for device in store.devices(owner) {
                    if claims
                        .and_then(|c| c.pin_device.as_ref())
                        .is_some_and(|id| *id != device.device_id)
                    {
                        continue;
                    }
                    if let Some(access) = device.access(owner) {
                        if !setup || full.as_deref() == Some(&device.device_id) {
                            owns |= access.is_owner();
                            delegated |= !access.is_owner();
                            role = role.max(Some(access.role));
                        } else {
                            sample |= access.role.permits(Access::Read);
                        }
                    }
                }
                (owns, delegated, role, sample)
            })
            .unwrap_or_default();
        let has_scope =
            claims.is_some_and(|claims| SCOPES.iter().any(|scope| claims.allows(scope)));
        let trusted=owner.as_ref().zip(claims).and_then(|(o,c)|{
            let id=self.preset_device(o,c)?;
            let access=self.0.store.lock().unwrap().access(o,&id)?;
            trust::policy(o,&id,c,&access)
        });
        let native = TOOLS
            .iter()
            .filter(|tool| {
                (role.is_some_and(|role| role.permits(tool.access))
                    || (sample && tool.name == "fs_read"))
                    && claims.is_some_and(|claims| claims.allows(scope_for(tool.access)))
            })
            .filter(|tool|crate::efficiency::select(opts,tool.name))
            .map(|tool| {
                if crate::efficiency::brief(opts){
                    return Tool::new(tool.name,tool.description,serde_json::Map::new()).with_annotations(
                        ToolAnnotations::new().read_only(tool.access.read_only()).destructive(!tool.access.read_only()).open_world(tool.open_world())
                    );
                }
                let mut schema = tool.schema();
                schema
                    .get_mut("properties")
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .insert(
                        "deviceId".into(),
                        json!({"type":"string"}),
                    );
                if tool.access==Access::DesktopWrite && !matches!(tool.name,"session_begin"|"session_end") {
                    schema["properties"]["inputSession"]=json!({"type":"string","format":"uuid","description":"Reuse first down token on this device."});
                    if tool.hold() && !matches!(tool.name,"mouse_down"|"key_down"){
                        schema["required"].as_array_mut().unwrap().push(json!("inputSession"));
                    }
                }
                let description=if trusted.is_some_and(|p|p.permits(tool.name)) && tool.description.contains("Ask the user") {
                    tool.description.replace("Ask the user first.","Preapproved for this owner/device only. Respect client prompts.")
                }else{tool.description.to_string()};
                let definition = Tool::new(tool.name, description, schema);
                #[cfg(feature = "dev-live-preview")]
                let definition = if tool.name=="window_screenshot" {
                    definition.with_meta(rmcp::model::MetaObject(
                        json!({"ui":{"resourceUri":PREVIEW},"openai/outputTemplate":PREVIEW,
                            "openai/widgetAccessible":true}).as_object().unwrap().clone()))
                } else { definition };
                definition.with_annotations(
                    ToolAnnotations::new()
                        .read_only(tool.access.read_only())
                        .destructive(
                            matches!(tool.access, Access::Write | Access::DevWrite)
                                || matches!(
                                    tool.name,
                                    "window_close" | "process_kill" | "app_close"
                                ),
                        )
                        .open_world(tool.open_world()),
                )
            });
        let devices = DEVICE_TOOLS.iter().filter(|(name, _, _)| match *name {
            "device_pair" => if setup { claims.is_some_and(|claims| claims.allows("devices:pair")) } else { dev },
            "device_status" => if setup { claims.is_some_and(|claims| claims.allows("files:read")) || role.is_some() } else { owner.is_some() },
            "device_list" => (setup && claims.is_some_and(|claims| claims.allows("files:read"))) || (dev && (!setup || role.is_some())) || (has_scope && delegated),
            "device_set_default" => (dev && (!setup || role.is_some())) || (has_scope && delegated),
            _ => dev && owns,
        }).map(|&(name, description, argument)| {
            let schema = match argument {
                Some("deviceId") => json!({"type":"object","properties":{"deviceId":{"type":"string"}},"additionalProperties":false}),
                Some(key) => json!({"type":"object","properties":{(key):{"type":"string"}},"required":[key],"additionalProperties":false}),
                None => json!({"type":"object","properties":{},"additionalProperties":false}),
            };
            Tool::new(name, description, schema.as_object().unwrap().clone())
                .with_annotations(ToolAnnotations::new().read_only(matches!(name, "device_list" | "device_status"))
                    .destructive(name == "device_unpair").open_world(false))
        });
        let sharing = ACCESS_TOOLS.iter().filter(|(name, _, _)| {
            if *name == "device_access_claim" { has_scope && (!setup || full.is_some()) } else { dev && owns }
        }).map(|&(name, description, keys)| {
            let properties: Map<_, _> = keys.iter().map(|&key| {
                let schema = if key == "role" {
                    json!({"type":"string","enum":["read","write","develop"]})
                } else {
                    json!({"type":"string"})
                };
                (key.to_owned(), schema)
            }).collect();
            let schema = json!({"type":"object","properties":properties,"required":keys,"additionalProperties":false});
            Tool::new(name, description, schema.as_object().unwrap().clone()).with_annotations(
                ToolAnnotations::new().read_only(name == "device_access_list")
                    .destructive(name == "device_access_revoke").open_world(false),
            )
        });
        let mut tools: Vec<_> = devices.chain(sharing).chain(native).collect();
        if let Some((o, c, id)) = owner
            .as_ref()
            .zip(claims)
            .and_then(|(o, c)| self.preset_device(o, c).map(|id| (o, c, id)))
        {
            let development = self.development_allowed(o, &id, c);
            tools.retain(|tool| preset_allows(tool.name.as_ref(), development));
        } else if let Some(owner) = owner.as_ref().filter(|_| dev && (!setup || role.is_some())) {
            tools.extend(self.external_tools(owner));
        } else {
            log_access("external_catalog_requires_dev_scope");
        }
        #[cfg(feature = "dev-execution")]
        if has_scope && role.is_some() && self.batch_enabled()
            && owner.as_ref().zip(claims).is_some_and(|(o, c)| {
                self.preset_device(o, c).is_none_or(|id| self.development_allowed(o, &id, c))
            })
        {
            tools.push(crate::execution::definition(true));
        }
        crate::efficiency::catalog(&mut tools,opts);
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let started=std::time::Instant::now();
        let name=request.name.clone();
        let max=crate::efficiency::limit(crate::efficiency::options(&context.meta))?;
        let key=claims(&context).filter(|c|c.owner().is_some()&&!c.capture_session.is_empty()&&SCOPES.iter().any(|s|c.allows(s))).map(|c|crate::efficiency::owner(&c.capture_session));
        let _active=crate::efficiency::Activity::start(key.unwrap_or_default(),&name);
        let result=if name=="agent_stats" && key.is_some(){
            if let Some(c)=claims(&context) && let Some(id)=&c.pin_device && !self.0.restricted_owner(&c.owner().unwrap(),id){
                return Ok(error("FORBIDDEN","Device grant no longer active").into());
            }
            crate::efficiency::report(key.unwrap(),request.arguments.as_ref().and_then(|a|a.get("summary")).is_some_and(|v|v==true))
        } else {
            self.dispatch_call(request,context).await?
        };
        Ok(crate::efficiency::finish(key.unwrap_or_default(),&name,started,max,result))
    }
}

impl Bridge {
    async fn dispatch_call(&self,request:CallToolRequestParams,context:RequestContext<RoleServer>)->Result<CallToolResponse,ErrorData>{
        #[cfg(feature = "dev-execution")]
        if request.name == crate::execution::NAME {
            return Ok(self
                .batch(request,&context).await);
        }
        self.single(request, context).await
    }
}

impl Bridge {
    #[cfg(feature = "dev-execution")]
    fn batch_enabled(&self) -> bool {
        execution_enabled(&self.0.setup_access)
    }

    #[cfg(feature = "dev-execution")]
    async fn batch(
        &self,
        mut request: CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> CallToolResponse {
        fn reject(code:&str,message:impl Into<String>)->CallToolResponse {error(code,message).into()}
        let mut args=request.arguments.take().unwrap_or_default();
        use crate::execution;
        let Some((claims, owner)) = claims(context).and_then(|c| Some((c, c.owner()?))) else {
            return reject("FORBIDDEN", "Sign in first.");
        };
        if !self.batch_enabled() || !SCOPES.iter().any(|s| claims.allows(s)) {
            return reject("FORBIDDEN", "Batch execution is disabled.");
        }
        let Some(_registration) = batch_cancel::register(&self.0, claims, context) else {
            return reject("INVALID_REQUEST", "Duplicate active request ID or batch capacity reached.");
        };
        let requested = args.remove("deviceId");
        if requested.as_ref().is_some_and(|v| !v.is_string()) {
            return reject("INVALID_REQUEST", "Invalid deviceId");
        }
        let requested = requested.as_ref().and_then(Value::as_str);
        if claims
            .pin_device
            .as_deref()
            .zip(requested)
            .is_some_and(|(a, b)| a != b)
        {
            return reject("FORBIDDEN", "PIN device mismatch");
        }
        let id = match self.select(&owner, claims.pin_device.as_deref().or(requested)) {
            Ok(id) => id,
            Err((code, msg)) => return reject(code, msg),
        };
        if self.0.setup_read_only && self.0.full_access_device().as_ref() != Some(&id) {
            return reject("FORBIDDEN", "Full Access required.");
        }
        let Some(grant) = self.0.store.lock().unwrap().access(&owner, &id) else {
            return reject("FORBIDDEN", "Grant unavailable.");
        };
        let policy=trust::policy(&owner,&id,claims,&grant);
        let route = match execution::inspect(&args) {
            Err(e) if e["code"]=="CONFIRMATION_REQUIRED" && policy.is_some() && !args.contains_key("requestConfirmation")=>{
                args.insert("requestConfirmation".into(),json!(true));
                match execution::inspect(&args) {
                    Ok(r) if policy.is_some_and(|p|p.covers(&r))=>r,
                    _=>return CallToolResult::structured_error(e).into(),
                }
            }
            Ok(r) => r,
            Err(e) => return CallToolResult::structured_error(e).into(),
        };
        let meta = |name: String, mut args:Map<String,Value>| async {
            if name != "device_list" {
                args.insert("deviceId".into(), json!(id));
            }
            let request = CallToolRequestParams::new(name).with_arguments(args);
            match self.single(request, context.clone()).await {
                Ok(CallToolResponse::Complete(r)) => r,
                _ => error("INTERNAL_ERROR", "Expected gateway result"),
            }
        };
        let valid = {
            let bridge = self.clone();
            let id = id.clone();
            let owner = owner.clone();
            let claims = claims.clone();
            let grant = grant.clone();
            let names = route.names.clone();
            Arc::new(move || {
                if !bridge.batch_enabled()
                    || claims.exp <= jsonwebtoken::get_current_timestamp()
                    || claims.capture_live.as_ref().is_some_and(|f| !f())
                    || (bridge.0.setup_read_only
                        && bridge.0.full_access_device().as_ref() != Some(&id))
                    || bridge.0.store.lock().unwrap().access(&owner, &id).as_ref() != Some(&grant)
                    || (claims.pin_device.is_some() && !bridge.0.restricted_owner(&owner, &id))
                {
                    return false;
                }
                let preset = bridge.preset_device(&owner, &claims);
                let restricted = preset.is_some() || bridge.0.restricted_owner(&owner, &id);
                if restricted && !bridge.development_allowed(&owner, &id, &claims) {
                    return false;
                }
                names.iter().all(|name| {
                    if matches!(name.as_str(), "device_list" | "device_status") {
                        return true;
                    }
                    TOOLS.iter().find(|t| t.name == name).is_some_and(|t| {
                        claims.allows(scope_for(t.access))
                            && grant.role.permits(t.access)
                            && bridge.native_enabled(
                                t.name,
                                &id,
                                &owner,
                                &claims,
                                preset.as_deref(),
                                restricted,
                            )
                    })
                })
            })
        };
        if !valid() {
            return reject("FORBIDDEN", "Batch tool, probe or grant denied.");
        }
        let identity=json!([owner,claims.pin_device,claims.capture_session,claims.exp,
            SCOPES.map(|s|claims.allows(s)),format!("{grant:?}"),self.0.development_enabled(&id)]);
        let trusted=policy.is_some_and(|p|p.covers(&route)) &&
            request.request_state.is_none() && request.input_responses.is_none();
        if !trusted && let Err(response)=execution::approval::confirm(&args,&request,context,&id,identity,true).await {
            trust::audit(&owner,&id,"execute","review_required_or_denied");
            return response;
        }
        if args.get("requestConfirmation")==Some(&Value::Bool(true)) {
            trust::audit(&owner,&id,"execute",if trusted {"owner_trusted"} else {"client_approved"});
        }
        if !valid() || context.ct.is_cancelled() {return reject("FORBIDDEN","Batch grant no longer valid");}
        if route.names.iter().all(|name| name.starts_with("device_")) {
            let result = execution::run(args, &id, Some(context), None, |name, args| async {
                if !valid() {
                    return error("FORBIDDEN", "Grant expired.");
                }
                meta(name, args).await
            })
            .await;
            return (if valid() {
                result
            } else {
                error("FORBIDDEN", "Grant expired.")
            }).into();
        }
        // Keep the caller's other paired devices off the agent connection.
        let mut devices = None;
        for name in route.names.iter().filter(|n| n.starts_with("device_")) {
            let r = meta(name.clone(), Map::new()).await;
            if r.is_error == Some(true) {
                return r.into();
            }
            if name == "device_list" {
                let [ContentBlock::Text(text)] = r.content.as_slice() else {
                    return reject("INVALID_RESULT", "Invalid device list");
                };
                devices = serde_json::from_str::<Value>(&text.text).ok();
                if devices.is_none() {
                    return reject("INVALID_RESULT", "Invalid device list");
                }
            }
        }
        let capture = claims.allows(scope_for(Access::DesktopRead))
            && self
                .dispatch_authorization(&owner, &id, Access::DesktopRead, true)
                .is_some();
        let managed = route.names.contains("session_begin");
        if managed && !capture {
            return reject("FORBIDDEN", "UI sessions require desktop read access.");
        }
        let token = context.meta.get_progress_token();
        let steps = args["steps"].as_array().unwrap().len();
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let progress = token.is_some().then_some(tx);
        let deadline_ms = execution::now_ms() + route.timeout.as_millis() as u64;
        let mut command = json!({"commandId":Uuid::new_v4().to_string(),"commandType":execution::COMMAND,"deviceId":id,"progress":token.is_some(),
            "plan":args,"grant":{"tools":route.names,"expiry":claims.exp,"deadline_ms":deadline_ms,"capture":capture,"screen":capture && grant.is_owner()}});
        if args.get("requestConfirmation")==Some(&Value::Bool(true)) {
            command["grant"]["approved_plan"]=json!(execution::approval::digest(&args));
        }
        let dispatch = async {
            let mut retries = 0;
            loop {
                let check = valid.clone();
                let guard = if route.input {
                    Some(execution::lane(&id).await)
                } else {
                    None
                };
                let response = self.0
                    .agents
                    .invoke_with_progress(
                        &id,
                        command.clone(),
                        None,
                        Some(Box::new(move || check())),
                        progress.clone(),
                    )
                    .await;
                drop(guard);
                // Only the explicit pre-action busy result is safe to retry.
                // Release the lane so the active client can finish its session.
                if !managed || retries >= 3 || !response.as_ref().is_ok_and(|v|
                    v["success"]==true && v["failed"]==true &&
                    v["data"]["code"]=="UI_SESSION_BUSY" && v["data"]["started"]==false)
                    || !valid() || execution::now_ms()+1000 >= deadline_ms {
                    break response;
                }
                retries += 1;
                tokio::time::sleep(Duration::from_millis(250 * retries)).await;
                command["commandId"]=json!(Uuid::new_v4().to_string());
            }
        };
        let notify = |n: usize| {
            let token = token.clone();
            async move {
                if let Some(token) = token {
                    let message = rmcp::model::ProgressNotificationParam::new(token, n as f64)
                        .with_total(steps as f64);
                    let _ = tokio::time::timeout(
                        Duration::from_millis(30),
                        context.peer.notify_progress(message),
                    )
                    .await;
                }
            }
        };
        let mut last = 0;
        let timeout = tokio::time::sleep(route.timeout);
        tokio::pin!(timeout, dispatch);
        let mut response = loop {
            tokio::select! {biased;
                _=context.ct.cancelled()=>return reject("COMMAND_CANCELLED","Batch cancelled."),
                _=&mut timeout=>return reject("BATCH_TIMEOUT","Batch deadline exceeded."),
                r=&mut dispatch=>break match r{Ok(v)=>v,Err(e)=>return reject("DEVICE_UNAVAILABLE",e.to_string())},
                Some(n)=rx.recv(),if token.is_some()=>{
                    if n>last && n<=steps {notify(n).await;last=n;}
                }
            }
        };
        if !valid() {
            return reject("FORBIDDEN", "Batch access expired or revoked.");
        }
        if response["success"] != true {
            return CallToolResult::structured_error(response["error"].take()).into();
        }
        let mut data = response["data"].take();
        if let Some(devices) = devices
            && let Some(rows) = data["steps"].as_array_mut()
        {
            for row in rows {
                if row["status"] == "ok" && route.lists.iter().any(|id| row["id"] == *id) {
                    row["data"] = devices.clone();
                }
            }
        }
        let mut reply = if response["failed"] == true {
            CallToolResult::structured_error(data)
        } else {
            CallToolResult::structured(data)
        };
        if capture && let Some(images) = response["images"].as_array() {
            for image in images.iter().take(4) {
                if let Ok(block @ ContentBlock::Image(_)) = serde_json::from_value(image.clone()) {
                    reply.content.push(block)
                }
            }
        }
        if let Some(done) = reply
            .structured_content
            .as_ref()
            .and_then(|v| v["steps"].as_array())
            .map(Vec::len)
            && done > last
            && done <= steps
        {
            notify(done).await;
        }
        reply.into()
    }

    fn native_enabled(
        &self,
        name: &str,
        id: &str,
        owner: &Owner,
        claims: &Claims,
        preset: Option<&str>,
        restricted: bool,
    ) -> bool {
        !restricted
            || DESKTOP_ONLY.contains(&name)
            || (OWNER_DEV.contains(&name)
                && preset.is_none_or(|selected| selected == id)
                && self.development_allowed(owner, id, claims))
    }

    async fn single(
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
        if let Some(id) = &claims.pin_device {
            if args
                .get("deviceId")
                .is_some_and(|value| value.as_str() != Some(id.as_str()))
                || !self.0.restricted_owner(&owner, id)
            {
                return Ok(error(
                    "FORBIDDEN",
                    "PIN access is restricted to the approved desktop.",
                )
                .into());
            }
            if request.name != "device_list" {
                args.insert("deviceId".into(), json!(id));
            }
        }
        let preset = self.preset_device(&owner, claims);
        if !DESKTOP_ONLY.contains(&request.name.as_ref())
            && preset.as_ref().is_some_and(|id| {
                !OWNER_DEV.contains(&request.name.as_ref())
                    || !self.development_allowed(&owner, id, claims)
            })
        {
            return Ok(error("FORBIDDEN", "Tool disabled by desktop-only configuration.").into());
        }
        let setup = self.0.setup_read_only;
        let full = self.0.full_access_device();
        let dev = claims.allows("dev:execute");
        let full_grant = full
            .as_ref()
            .and_then(|id| self.0.store.lock().unwrap().access(&owner, id));
        if setup
            && match request.name.as_ref() {
                "device_pair" => !claims.allows("devices:pair"),
                "device_list" | "device_status" => {
                    !claims.allows("files:read") && full_grant.is_none()
                }
                name if full.is_none() => name != "fs_read",
                _ => false,
            }
        {
            return Ok(error(
                "FORBIDDEN",
                "This tool requires enrollment or local Full Access approval.",
            )
            .into());
        }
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
            let member_operation =
                matches!(request.name.as_ref(), "device_list" | "device_set_default")
                    && SCOPES.iter().any(|scope| claims.allows(scope))
                    && self.0.store.lock().unwrap().devices(&owner).any(|device| {
                        (!setup || full.as_deref() == Some(&device.device_id))
                            && device
                                .access(&owner)
                                .is_some_and(|access| !access.is_owner())
                    });
            let onboarding_tool =
                setup && matches!(request.name.as_ref(), "device_pair" | "device_list");
            if setup
                && request.name == "device_unpair"
                && args.get("pairedDeviceId").and_then(Value::as_str) != full.as_deref()
            {
                return Ok(error(
                    "FORBIDDEN",
                    "This device requires local Full Access approval.",
                )
                .into());
            }
            if setup && request.name == "device_set_default" && full_grant.is_none() {
                return Ok(error(
                    "FORBIDDEN",
                    "This device requires local Full Access approval.",
                )
                .into());
            }
            if !onboarding_tool && !dev && !member_operation {
                return Ok(error("FORBIDDEN", "Access denied. Required scope: dev:execute").into());
            }
            return Ok(self
                .device_call(
                    &owner,
                    &request.name,
                    &args,
                    !onboarding_tool && !dev,
                    claims,
                )
                .into());
        }
        if ACCESS_TOOLS.iter().any(|entry| entry.0 == request.name) {
            let allowed = if request.name == "device_access_claim" {
                SCOPES.iter().any(|scope| claims.allows(scope))
            } else {
                claims.allows("dev:execute")
            };
            let setup_allowed = !setup
                || match request.name.as_ref() {
                    "device_access_claim" => full.is_some(),
                    "device_access_confirm" => {
                        full_grant.as_ref().is_some_and(DeviceAccess::is_owner)
                    }
                    _ => {
                        full_grant.as_ref().is_some_and(DeviceAccess::is_owner)
                            && args.get("deviceId").and_then(Value::as_str) == full.as_deref()
                    }
                };
            if !allowed || !setup_allowed {
                return Ok(error(
                    "FORBIDDEN",
                    "OAuth scope or device approval does not allow this device access operation.",
                )
                .into());
            }
            return Ok(self
                .access_call(&owner, &request.name, &args, full.as_deref())
                .into());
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
        let scope = scope_for(tool.access);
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
        // HTTP is stateless. The capability separates concurrent clients even
        // when they share an OAuth subject. Only a digest travels to the agent.
        let restoring = matches!(tool.name,"session_begin"|"session_end") || args.contains_key("uiSession");
        if restoring && (args.contains_key("inputSession") || !claims.allows(scope_for(Access::DesktopRead))) {
            return Ok(error("FORBIDDEN","UI sessions need desktop read/write and cannot mix held input.").into());
        }
        let input = if tool.access == Access::DesktopWrite {
            match args.remove("inputSession") {
                Some(value) => match value.as_str().and_then(|v| Uuid::parse_str(v).ok()) {
                    Some(token) => Some(token),
                    None => return Ok(error("INVALID_REQUEST", "Invalid inputSession").into()),
                },
                None if matches!(tool.name, "key_down" | "mouse_down") => Some(Uuid::new_v4()),
                None if tool.hold() => {
                    return Ok(error("INVALID_REQUEST", "Missing inputSession").into());
                }
                None => None,
            }
        } else {
            None
        };
        if let Err(failure) = tool.validate_local(&args) {
            return Ok(CallToolResult::structured_error(json!(failure)).into());
        }
        let capture_candidate = crate::desktop::feedback::supported(tool.command)
            && (!restoring || args.contains_key("autoScreenshot"))
            && args.get("autoScreenshot").is_none_or(|v| v != "off")
            && (args.contains_key("autoScreenshot")
                || !args.contains_key("expectedHitWindowHandle"));
        let id = match self.select(&owner, requested.as_ref().and_then(Value::as_str)) {
            Ok(id) => id,
            Err((code, message)) => return Ok(error(code, message).into()),
        };
        #[cfg(feature = "dev-execution")]
        let _lane = if tool.access == Access::DesktopWrite {
            tokio::select! {
                _ = context.ct.cancelled() => return Ok(error("COMMAND_CANCELLED", "Cancelled").into()),
                guard = crate::execution::lane(&id) => Some(guard),
            }
        } else {
            None
        };
        let extended = !DESKTOP_ONLY.contains(&tool.name)
            && (preset.is_some() || self.0.restricted_owner(&owner, &id));
        if !self.native_enabled(tool.name, &id, &owner, claims, preset.as_deref(), extended) {
            return Ok(error("FORBIDDEN", "Tool disabled on this device.").into());
        }
        let sample =
            crate::setup::permits_sample(tool.command, args.get("path").and_then(Value::as_str));
        if setup && !sample && full.as_deref() != Some(&id) {
            return Ok(error(
                "FORBIDDEN",
                "This device requires local Full Access approval.",
            )
            .into());
        }
        let Some(authorize) = self.dispatch_authorization(&owner, &id, tool.access, !sample) else {
            return Ok(error(
                "FORBIDDEN",
                "Your grant does not allow this tool on the selected device.",
            )
            .into());
        };
        let session_read = if restoring {
            let Some(read) = self.dispatch_authorization(&owner, &id, Access::DesktopRead, true) else {
                return Ok(error("FORBIDDEN", "UI sessions require desktop read access.").into());
            };
            Some(read)
        } else { None };
        let actual_access=self.0.store.lock().unwrap().access(&owner,&id);
        if actual_access.is_some_and(|a|trust::policy(&owner,&id,claims,&a).is_some_and(|p|p.permits(tool.name))) {
            trust::audit(&owner,&id,tool.name,"owner_trusted");
        }
        let gateway = Arc::downgrade(&self.0);
        let target = id.clone();
        let caller = owner.clone();
        let live = claims.capture_live.clone();
        let expiry = claims.exp;
        let authorize: Box<dyn Fn() -> bool + Send> = Box::new(move || {
            authorize()
                && session_read.as_ref().is_none_or(|read| read()
                    && expiry > jsonwebtoken::get_current_timestamp()
                    && live.as_ref().is_none_or(|valid| valid()))
                && (!extended
                    || (expiry > jsonwebtoken::get_current_timestamp()
                        && live.as_ref().is_none_or(|valid| valid())
                        && gateway.upgrade().is_some_and(|g| {
                            g.development_enabled(&target) && g.restricted_owner(&caller, &target)
                        })))
        });
        let capture = (capture_candidate && claims.allows(scope_for(Access::DesktopRead)))
            .then(|| self.dispatch_authorization(&owner, &id, Access::DesktopRead, true))
            .flatten();
        if capture_candidate && args.contains_key("autoScreenshot") && capture.is_none() {
            return Ok(error("FORBIDDEN", "Screenshot access required on this device.").into());
        }
        let can_capture = capture.is_some();
        let image_grant = self.0.images.as_ref().and_then(|cache| {
            if !(can_capture || matches!(tool.name, "screen_screenshot" | "window_screenshot"))
                || !claims.allows(scope_for(Access::DesktopRead))
                || !cache.accepts(context.extensions.get::<Parts>()?)
            {
                return None;
            }
            // Snapshot the exact grant before the worker runs. Never authorize
            // an old screenshot using a newly issued grant.
            let read = self.dispatch_authorization(&owner, &id, Access::DesktopRead, true)?;
            let live = claims.capture_live.clone();
            Some((
                cache,
                Box::new(move || read() && live.as_ref().is_none_or(|f| f())),
            ))
        });
        // Only the owner may switch implicit Auto from a window to the virtual desktop.
        // screen_screenshot uses the same DesktopRead scope and device grant.
        let screen_allowed = can_capture
            && !args.contains_key("autoScreenshot")
            && self
                .0
                .store
                .lock()
                .unwrap()
                .access(&owner, &id)
                .is_some_and(|a| a.is_owner());
        if screen_allowed {
            args.insert("screenCaptureGranted".into(), json!(true));
        }
        let authorize: Box<dyn Fn() -> bool + Send> = if let Some(read) = capture {
            let live = claims.capture_live.clone();
            let expiry = claims.exp;
            args.insert("captureExpiry".into(), json!(expiry));
            if input.is_none() {
                let key = crate::tools::sha256(
                    json!(["capture", owner, id, claims.capture_session])
                        .to_string()
                        .as_bytes(),
                );
                args.insert("inputOwner".into(), json!(key));
                args.insert("inputExpiry".into(), json!(expiry));
            }
            Box::new(move || {
                authorize()
                    && read()
                    && expiry > jsonwebtoken::get_current_timestamp()
                    && live.as_ref().is_none_or(|check| check())
            })
        } else {
            authorize
        };
        tool.apply_alias(&mut args);
        args.insert("commandId".into(), json!(Uuid::new_v4().to_string()));
        if let Some(token) = input {
            let digest =
                crate::tools::sha256(json!([owner, id, token.to_string()]).to_string().as_bytes());
            args.insert("inputOwner".into(), json!(digest));
            args.insert("inputExpiry".into(), json!(claims.exp));
        }
        if matches!(tool.name,"window_list"|"ui_tree") && args.contains_key("cacheMs"){
            args.insert("inputOwner".into(),json!(crate::tools::sha256(json!(["meta-read",owner,id,claims.capture_session]).to_string().as_bytes())));
            args.insert("inputExpiry".into(),json!(claims.exp));
        }
        if restoring {
            let key = crate::tools::sha256(json!(["ui-restore",owner,id,claims.capture_session]).to_string().as_bytes());
            args.insert("inputOwner".into(),json!(key));
            args.insert("inputExpiry".into(),json!(claims.exp));
        }
        args.insert("commandType".into(), json!(tool.command));
        args.insert("deviceId".into(), json!(&id));
        let result = tokio::select! {
            _ = context.ct.cancelled() => error("COMMAND_CANCELLED","MCP client cancelled the call."),
            result = self.0.agents.invoke_checked(&id, Value::Object(args), None, Some(authorize)) => match result {
                Ok(response) if response["success"] == true => {
                    let mut data=response["data"].clone();
                    if crate::desktop::feedback::supported(tool.command) && data.get("pngBase64").is_some()
                        && (!can_capture || (data["feedback"]["mode"]=="screen" && (!screen_allowed
                            || !self.0.store.lock().unwrap().access(&owner,&id).is_some_and(|a|a.is_owner())))
                        || claims.exp<=jsonwebtoken::get_current_timestamp()
                        || claims.capture_live.as_ref().is_some_and(|f|!f())
                        || self.dispatch_authorization(&owner,&id,Access::DesktopRead,true).is_none()) {
                        data.as_object_mut().unwrap().remove("pngBase64");
                        data["feedback"]=json!({"status":"skipped","code":"CAPTURE_ACCESS_EXPIRED"});
                    }
                    #[cfg(feature="dev-live-preview")]
                    if tool.name=="window_screenshot" { data["deviceId"]=json!(&id); }
                    if tool.hold() && let Some(token)=input{data["inputSession"]=json!(token.to_string());}
                    let mut result = success(data);
                    if let Some((cache, allowed)) = image_grant {
                        cache.attach(&mut result, claims.exp, allowed);
                    }
                    result
                },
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
    fn dispatch_authorization(
        &self,
        owner: &Owner,
        id: &str,
        access: Access,
        require_full: bool,
    ) -> Option<Box<dyn Fn() -> bool + Send + Sync>> {
        if require_full
            && self.0.setup_read_only
            && self.0.full_access_device().as_deref() != Some(id)
        {
            return None;
        }
        let grant: DeviceAccess = self.0.store.lock().unwrap().access(owner, id)?;
        if !grant.role.permits(access) {
            return None;
        }
        let gateway = Arc::downgrade(&self.0);
        let owner = owner.clone();
        let id = id.to_owned();
        // A revoked or replaced grant cannot authorize a command already queued.
        Some(Box::new(move || {
            gateway.upgrade().is_some_and(|gateway| {
                (!require_full
                    || !gateway.setup_read_only
                    || gateway.full_access_device().as_deref() == Some(&id))
                    && gateway.store.lock().unwrap().access(&owner, &id).as_ref() == Some(&grant)
            })
        }))
    }

    fn development_allowed(&self, owner: &Owner, id: &str, claims: &Claims) -> bool {
        self.0.restricted_owner(owner, id)
            && self.0.development_enabled(id)
            && (claims.pin_device.is_none()
                || (claims.pin_device.as_deref() == Some(id)
                    && SCOPES.iter().all(|scope| claims.allows(scope))))
    }

    fn preset_device(&self, owner: &Owner, claims: &Claims) -> Option<String> {
        if let Some(id) = &claims.pin_device {
            return Some(id.clone());
        }
        if let Ok(id) = self.select(owner, None) {
            return self.0.restricted_owner(owner, &id).then_some(id);
        }
        // Keep the same catalog when the only paired agent goes offline.
        let store = self.0.store.lock().unwrap();
        let mut devices = store.devices(owner);
        let device = devices.next()?;
        (device.owner == *owner
            && devices.next().is_none()
            && self.0.desktop_only(&device.device_id))
        .then(|| device.device_id.clone())
    }

    fn external_tools(&self, owner: &Owner) -> Vec<Tool> {
        let default = self.select(owner, None).ok();
        let full = self.0.full_access_device();
        let store = self.0.store.lock().unwrap();
        let allowed_device = |id: &str| {
            (!self.0.setup_read_only || full.as_deref() == Some(id))
                && !(self.0.desktop_only(id)
                    && store.access(owner, id).is_some_and(|a| a.is_owner()))
        };
        let mut tools = BTreeMap::<_, Option<Tool>>::new();
        // Seed the selected device's contracts. Other devices may add names, but
        // may not replace the selected definition with a conflicting schema.
        let selected: BTreeMap<_, _> = default
            .filter(|id| {
                allowed_device(id)
                    && store
                        .access(owner, id)
                        .is_some_and(|access| access.role == Role::Develop)
            })
            .into_iter()
            .flat_map(|id| self.0.agents.external_tools(&id))
            .map(|tool| (tool.name.clone(), tool))
            .collect();
        for device in store.devices(owner).filter(|device| {
            allowed_device(&device.device_id)
                && device
                    .access(owner)
                    .is_some_and(|access| access.role == Role::Develop)
        }) {
            for tool in self.0.agents.external_tools(&device.device_id) {
                if selected.contains_key(&tool.name) {
                    continue;
                }
                tools
                    .entry(tool.name.clone())
                    .and_modify(|entry| {
                        if entry
                            .as_ref()
                            .is_some_and(|first| !same_tool_contract(first, &tool))
                        {
                            *entry = None;
                        }
                    })
                    .or_insert(Some(tool));
            }
        }
        selected
            .into_values()
            .chain(tools.into_values().flatten())
            .take(MAX_SHARED_TOOLS)
            .collect()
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
        if self.0.restricted_owner(owner, &id) {
            return error("FORBIDDEN", "External tools disabled on this device.");
        }
        let Some(authorize) = self.dispatch_authorization(owner, &id, Access::DevWrite, true)
        else {
            return error(
                "FORBIDDEN",
                "External tools require develop access on the selected device.",
            );
        };
        if !self.0.agents.online(&id) {
            return error("DEVICE_UNAVAILABLE", "Windows Agent is offline");
        }
        let Some(expected_tool) = self
            .external_tools(owner)
            .into_iter()
            .find(|tool| tool.name == name)
        else {
            return error(
                "INVALID_REQUEST",
                "This tool has no shared definition. Select a default device and refresh tools/list.",
            );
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
            result = self.0.agents.invoke_checked(&id, command, Some(expected_tool), Some(authorize)) => match result {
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

    fn access_call(
        &self,
        owner: &Owner,
        name: &str,
        args: &Map<String, Value>,
        approved_device: Option<&str>,
    ) -> CallToolResult {
        let Some((_, _, keys)) = ACCESS_TOOLS.iter().find(|entry| entry.0 == name) else {
            return error("UNKNOWN_TOOL", "Unknown device access operation.");
        };
        if args.len() != keys.len()
            || keys.iter().any(|key| {
                args.get(*key)
                    .and_then(Value::as_str)
                    .is_none_or(|value| value.is_empty() || value.len() > 64)
            })
        {
            return error(
                "INVALID_REQUEST",
                "Supply the required device access arguments.",
            );
        }
        let arg = |key: &str| args[key].as_str().unwrap();
        let mut store = self.0.store.lock().unwrap();
        let unavailable = || {
            error(
                "INVITATION_UNAVAILABLE",
                "The device access invitation is unavailable.",
            )
        };
        let not_found = || {
            error(
                "DEVICE_NOT_FOUND",
                "No device with that ID is owned by this account.",
            )
        };
        let store_error = || {
            error(
                "INTERNAL_ERROR",
                "The device access store could not be updated.",
            )
        };
        match name {
            "device_access_invite" => {
                let Ok(role) = serde_json::from_value::<Role>(args["role"].clone()) else {
                    return error("INVALID_REQUEST", "Role must be read, write, or develop.");
                };
                if store.grants(owner, arg("deviceId")).is_none() {
                    return not_found();
                }
                match store.invite(owner, arg("deviceId"), role) {
                    Some((id, code, lifetime)) => success(
                        json!({"inviteId":id,"inviteCode":code,"expiresInSeconds":lifetime}),
                    ),
                    None => error(
                        "INVITATION_LIMIT",
                        "This device has reached its invitation or grant limit.",
                    ),
                }
            }
            "device_access_claim" => {
                let code = arg("inviteCode");
                if !valid_hex(code, 32) {
                    return unavailable();
                }
                match store.claim_invite(owner, code) {
                    Some((id, code)) => success(json!({"inviteId":id,"confirmationCode":code})),
                    None => unavailable(),
                }
            }
            "device_access_confirm" => {
                let code = arg("confirmationCode");
                if !valid_hex(code, 32) {
                    return unavailable();
                }
                match store.confirm_invite(owner, arg("inviteId"), code, approved_device) {
                    Ok(Some(grant)) => success(json!(grant)),
                    Ok(None) => unavailable(),
                    Err(_) => store_error(),
                }
            }
            "device_access_list" => {
                let id = arg("deviceId");
                let (Some(grants), Some(pending)) =
                    (store.grants(owner, id), store.pending_invites(owner, id))
                else {
                    return not_found();
                };
                success(json!({"grants":grants,"pendingInvitations":pending}))
            }
            "device_access_revoke" => {
                match store.revoke_grant(owner, arg("deviceId"), arg("grantId")) {
                    Ok(true) => message("Device access revoked."),
                    Ok(false) => error(
                        "GRANT_NOT_FOUND",
                        "No matching grant on a device owned by this account.",
                    ),
                    Err(_) => store_error(),
                }
            }
            _ => error("UNKNOWN_TOOL", "Unknown device access operation."),
        }
    }

    fn device_call(
        &self,
        owner: &Owner,
        tool: &str,
        args: &Map<String, Value>,
        delegated_only: bool,
        claims: &Claims,
    ) -> CallToolResult {
        let mut store = self.0.store.lock().unwrap();
        match tool {
            "device_list" => {
                let preferred = store.preferred(owner);
                let devices = store
                    .devices(owner)
                    .filter(|device| {
                        claims
                            .pin_device
                            .as_ref()
                            .is_none_or(|id| *id == device.device_id)
                    })
                    .filter_map(|device| {
                        let access = device.access(owner)?;
                        if delegated_only && access.is_owner() {
                            return None;
                        }
                        Some(json!({
                            "deviceId":device.device_id,"name":device.device_name,
                            "online":self.0.agents.online(&device.device_id),
                            "isDefault":preferred == Some(device.device_id.as_str()),
                            "accessRole":access.role,"isOwner":access.is_owner(),
                        }))
                    })
                    .collect::<Vec<_>>();
                if devices.is_empty() {
                    log_access("no_devices_paired_to_caller");
                }
                CallToolResult::success(vec![ContentBlock::text(json!(devices).to_string())])
            }
            "device_pair" => {
                let confirmation = args
                    .get("code")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|code| valid_hex(code, 16))
                    .and_then(|code| store.claim(owner, code, claims.verified_email()));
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
                if delegated_only
                    && !store
                        .access(owner, id)
                        .is_some_and(|access| !access.is_owner())
                {
                    return error(
                        "DEVICE_NOT_FOUND",
                        "No device with that ID is shared with this account.",
                    );
                }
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
        if let Some(id) = requested
            .map(str::trim)
            .filter(|id| !id.is_empty() && !id.eq_ignore_ascii_case("default"))
        {
            if store.access(owner, id).is_none() {
                let reason = if !device_id_valid(id) {
                    "explicit_device_id_invalid_format"
                } else if store.contains_device(id) {
                    "explicit_device_id_denied_for_caller"
                } else {
                    "explicit_device_id_not_in_store"
                };
                drop(store);
                log_access(reason);
                return Err((
                    "DEVICE_NOT_FOUND",
                    "No device with that ID is paired to this account.",
                ));
            }
            return Ok(id.to_owned());
        }
        let mut devices = store.devices(owner).peekable();
        if devices.peek().is_none() {
            return Err((
                "NO_PAIRED_DEVICE",
                "No Windows device is paired to the current OAuth account. In AgentBridge Shared, select the account that paired the device.",
            ));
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

pub(crate) fn success(mut data: Value) -> CallToolResult {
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::{SinkExt, StreamExt};
    use tokio::{
        net::{TcpListener, TcpStream},
        task::JoinHandle,
        time::{sleep, timeout},
    };
    use tokio_tungstenite::{
        MaybeTlsStream, WebSocketStream, connect_async,
        tungstenite::{Message, client::IntoClientRequest},
    };

    use crate::shared_auth::tests::Issuer;

    use super::*;

    type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
    #[cfg(feature = "dev-execution")]
    mod execution {
        include!("execution_shared_tests.rs");
    }
    pub(super) mod gemini {
        include!("shared_images_tests.rs");
    }
    const PROTOCOL: &str = "2025-11-25";

    struct TestGateway {
        base: String,
        http: reqwest::Client,
        server: JoinHandle<()>,
        store_dir: Arc<tempfile::TempDir>,
    }

    impl Drop for TestGateway {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl TestGateway {
        async fn start(issuer: &Issuer) -> Result<Self> {
            Self::start_with_store(issuer, Arc::new(tempfile::tempdir()?)).await
        }

        async fn start_with_store(
            issuer: &Issuer,
            store_dir: Arc<tempfile::TempDir>,
        ) -> Result<Self> {
            Self::start_with_policy(issuer, store_dir, false).await
        }

        async fn start_with_policy(
            issuer: &Issuer,
            store_dir: Arc<tempfile::TempDir>,
            setup_read_only: bool,
        ) -> Result<Self> {
            Self::configured(issuer, store_dir, setup_read_only, false).await
        }

        async fn configured(
            issuer: &Issuer,
            store_dir: Arc<tempfile::TempDir>,
            setup_read_only: bool,
            images_enabled: bool,
        ) -> Result<Self> {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let base = format!("http://{}", listener.local_addr()?);
            let public = https_origin("https://agentbridge.test/")?;
            let resource = public.join("mcp")?.to_string();
            let challenge = oauth_challenge(&public, &resource, setup_read_only)?;
            let state = Arc::new(Gateway {
                images: images_enabled.then(|| images::Cache::new(&public)),
                issuer: issuer.url().into(),
                resource,
                challenge,
                auth: Some(issuer.auth().await?),
                store: Mutex::new(Store::open(&store_dir.path().join("devices.json"))?),
                agents: Agents::default(),
                setup_read_only,
                setup_access: store_dir.path().join(crate::setup::FULL_ACCESS_FILE),
            });
            let app = app(state, &public);
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let http = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()?;
            Ok(Self {
                base,
                http,
                server,
                store_dir,
            })
        }

        async fn pair(&self, mcp: &Mcp, name: &str, credential: &str) -> Result<String> {
            let pending: Value = self
                .http
                .post(format!("{}/api/pairing/start", self.base))
                .json(&json!({"deviceName":name,"deviceToken":credential}))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let claim = mcp
                .call("device_pair", json!({"code":pending["code"]}))
                .await?;
            let confirmation = claim["content"][0]["text"]
                .as_str()
                .context("missing confirmation")?
                .split_whitespace()
                .last()
                .context("empty confirmation")?;
            assert!(valid_hex(confirmation, 16), "{claim}");
            let result = self
                .http
                .post(format!("{}/api/pairing/confirm", self.base))
                .json(
                    &json!({"deviceId":pending["deviceId"],"code":pending["code"],
                    "confirmationCode":confirmation,"deviceToken":credential}),
                )
                .send()
                .await?;
            assert_eq!(result.status(), StatusCode::NO_CONTENT);
            Ok(pending["deviceId"]
                .as_str()
                .context("missing device ID")?
                .into())
        }

        async fn socket(
            &self,
            id: &str,
            credential: &str,
        ) -> Result<Socket, tokio_tungstenite::tungstenite::Error> {
            Self::connect(&self.base, id, credential).await
        }

        async fn connect(
            base: &str,
            id: &str,
            credential: &str,
        ) -> Result<Socket, tokio_tungstenite::tungstenite::Error> {
            let address = base.replacen("http://", "ws://", 1);
            let mut request =
                format!("{address}/hubs/agent?deviceId={id}").into_client_request()?;
            request.headers_mut().insert(
                header::AUTHORIZATION,
                format!("Bearer {credential}").parse().unwrap(),
            );
            connect_async(request).await.map(|(socket, _)| socket)
        }

        async fn agent(&self, id: &str, credential: &str, catalog: Value) -> Result<Socket> {
            let mut socket = self.socket(id, credential).await?;
            send(&mut socket, json!({"protocol":"json","version":1})).await?;
            assert_eq!(next(&mut socket).await?["agentBridgeExternalCatalog"], 1);
            let names: Vec<_> = catalog
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].clone())
                .collect();
            send(
                &mut socket,
                json!({"type":1,"target":"UpdateExternalCatalog","arguments":[catalog]}),
            )
            .await?;
            timeout(Duration::from_secs(3), async {
                loop {
                    let snapshot = self
                        .device_get("catalog", id, credential)
                        .await?
                        .json::<Value>()
                        .await?;
                    let actual = snapshot["external"].as_array().context("missing catalog")?;
                    if snapshot["online"] == true
                        && actual.len() == names.len()
                        && names.iter().all(|name| actual.contains(name))
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await??;
            Ok(socket)
        }

        async fn device_get(
            &self,
            route: &str,
            id: &str,
            credential: &str,
        ) -> Result<reqwest::Response> {
            Ok(self
                .http
                .get(format!("{}/api/pairing/{route}?deviceId={id}", self.base))
                .bearer_auth(credential)
                .send()
                .await?)
        }
    }

    struct Mcp {
        http: reqwest::Client,
        url: String,
        token: String,
    }

    impl Mcp {
        async fn open(gateway: &TestGateway, token: String) -> Result<Self> {
            let mcp = Self::with_token(gateway, token);
            let init = mcp.post(json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
                "protocolVersion":PROTOCOL,"capabilities":{},"clientInfo":{"name":"test","version":"1"}
            }})).await?.error_for_status()?;
            assert_eq!(
                init.json::<Value>().await?["result"]["serverInfo"]["name"],
                "AgentBridge Rust Shared"
            );
            assert_eq!(
                mcp.post(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
                    .await?
                    .status(),
                StatusCode::ACCEPTED
            );
            Ok(mcp)
        }

        fn with_token(gateway: &TestGateway, token: String) -> Self {
            Self {
                http: gateway.http.clone(),
                url: format!("{}/mcp", gateway.base),
                token,
            }
        }

        async fn post(&self, message: Value) -> Result<reqwest::Response> {
            let request = self
                .http
                .post(&self.url)
                .bearer_auth(&self.token)
                .header(header::ACCEPT, "application/json, text/event-stream")
                .header("mcp-protocol-version", PROTOCOL);
            Ok(request.json(&message).send().await?)
        }

        async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
            let reply: Value = self
                .post(json!({"jsonrpc":"2.0","id":Uuid::new_v4().to_string(),"method":method,"params":params}))
                .await?
                .error_for_status()?
                .json()
                .await?;
            reply
                .get("result")
                .cloned()
                .with_context(|| format!("{method} failed: {reply}"))
        }

        async fn list(&self) -> Result<Value> {
            self.rpc("tools/list", json!({})).await
        }

        async fn call(&self, name: &str, args: Value) -> Result<Value> {
            self.rpc("tools/call", json!({"name":name,"arguments":args}))
                .await
        }

        async fn devices(&self) -> Result<Value> {
            let result = self.call("device_list", json!({})).await?;
            Ok(serde_json::from_str(
                result["content"][0]["text"]
                    .as_str()
                    .context("missing device list")?,
            )?)
        }
    }

    async fn send(socket: &mut Socket, value: Value) -> Result<()> {
        socket
            .send(Message::Text(format!("{value}\x1e").into()))
            .await?;
        Ok(())
    }

    async fn next(socket: &mut Socket) -> Result<Value> {
        timeout(Duration::from_secs(3), async {
            loop {
                let frame = socket.next().await.context("socket closed")??;
                if let Message::Text(text) = frame {
                    let value: Value = serde_json::from_str(text.trim_end_matches('\x1e'))?;
                    if value["type"] != 6 {
                        return Ok(value);
                    }
                    send(socket, json!({"type":6})).await?;
                }
            }
        })
        .await?
    }

    fn definition(name: &str, arg: &str) -> Value {
        json!({"name":name,"inputSchema":{
            "type":"object","properties":{(arg):{"type":"string"}},
            "required":[arg],"additionalProperties":false
        }})
    }

    fn listed<'a>(catalog: &'a Value, name: &str) -> Option<&'a Value> {
        catalog["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
    }

    async fn complete(socket: &mut Socket, tool: &str, id: &str, args: Value) -> Result<String> {
        let message = next(socket).await?;
        assert_eq!(message["target"], "ReceiveCommand");
        let command = &message["arguments"][0];
        assert_eq!(command["deviceId"], id);
        assert_eq!(command["toolName"], tool);
        assert_eq!(command["arguments"], args);
        let command_id = command["commandId"].as_str().context("missing commandId")?;
        send(socket, json!({"type":1,"target":"SubmitResult","arguments":[{
            "commandId":command_id,"success":true,"data":{
                "content":[{"type":"text","text":"loopback agent reply"}],"structuredContent":{"deviceId":id}
            }
        }]})).await?;
        Ok(command_id.into())
    }

    #[tokio::test]
    #[ignore = "requires an isolated default Full Pack install in AGENTBRIDGE_TEST_EXTERNAL_ROOT"]
    async fn installed_full_pack_matches_shared_baseline_and_dispatches_real_providers()
    -> Result<()> {
        let root = std::path::PathBuf::from(
            std::env::var_os("AGENTBRIDGE_TEST_EXTERNAL_ROOT")
                .context("Set AGENTBRIDGE_TEST_EXTERNAL_ROOT")?,
        );
        let config: crate::Config = serde_json::from_slice(&std::fs::read(
            root.parent()
                .context("Missing profile directory")?
                .join("config.json"),
        )?)?;
        let host = external::Host::with_root(&config.external_mcp, &[], &root);
        let tools =
            crate::gateway::external_tools(&host, config.gateway.external_tool_allowlist()).await;
        let baseline: std::collections::BTreeSet<_> =
            include_str!("../tests/rust-shared-baseline.txt")
                .lines()
                .collect();
        assert_eq!(baseline.len(), 194);
        assert_eq!(
            tools.len(),
            87,
            "{:?}",
            tools.iter().map(|tool| &tool.name).collect::<Vec<_>>()
        );

        let issuer = Issuer::start().await?;
        let gateway =
            TestGateway::start_with_policy(&issuer, Arc::new(tempfile::tempdir()?), true).await?;
        let token = issuer.token_with(
            "owner",
            "original",
            json!({"scope":"devices:pair files:read files:write dev:execute"}),
        )?;
        let mcp = Mcp::open(&gateway, token).await?;
        let credential = "a".repeat(64);
        let id = gateway.pair(&mcp, "Full Pack fixture", &credential).await?;
        std::fs::write(
            gateway
                .store_dir
                .path()
                .join(crate::setup::FULL_ACCESS_FILE),
            &id,
        )?;
        let mut socket = gateway
            .agent(&id, &credential, serde_json::to_value(&tools)?)
            .await?;
        let catalog = mcp.list().await?;
        let actual: std::collections::BTreeSet<_> = catalog["tools"]
            .as_array()
            .context("Missing tools/list")?
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(actual, baseline);
        eprintln!("Shared tools/list definitions matched 194 baseline names");

        for (tool, args) in [
            ("chrome-devtools.list_pages", json!({})),
            ("playwright.browser_tabs", json!({"action":"list"})),
            ("memory.read_graph", json!({})),
            (
                "sequential-thinking.sequentialthinking",
                json!({
                    "thought":"Temporary installer verification", "nextThoughtNeeded":false, "thoughtNumber":1,"totalThoughts":1
                }),
            ),
        ] {
            let dispatch = async {
                let message = next(&mut socket).await?;
                let command = &message["arguments"][0];
                assert_eq!(message["target"], "ReceiveCommand");
                assert_eq!(command["toolName"], tool);
                let arguments = command["arguments"]
                    .as_object()
                    .cloned()
                    .context("Expected tool arguments")?;
                let reply = host
                    .call(CallToolRequestParams::new(tool).with_arguments(arguments))
                    .await?;
                let rmcp::model::CallToolResponse::Complete(result) = reply else {
                    anyhow::bail!("Unexpected pending response for {tool}");
                };
                assert_ne!(result.is_error, Some(true), "{tool}: {:?}", result.content);
                send(
                    &mut socket,
                    json!({"type":1,"target":"SubmitResult","arguments":[{
                        "commandId":command["commandId"], "success":true, "data": result
                    }]}),
                )
                .await?;
                Ok::<_, anyhow::Error>(())
            };
            let (reply, sent) = tokio::join!(mcp.call(tool, args), dispatch);
            sent?;
            assert_ne!(reply?["isError"], true, "{tool}");
            eprintln!("{tool}: OK");
        }
        Ok(())
    }

    #[tokio::test]
    async fn efficiency_shared_contract() -> Result<()> {
        let issuer=Issuer::start().await?;
        let g=TestGateway::start(&issuer).await?;
        let m=Mcp::open(&g,issuer.token("owner","original")?).await?;
        let id=g.pair(&m,"efficiency fixture",&"c".repeat(64)).await?;
        let _socket=g.agent(&id,&"c".repeat(64),json!([])).await?;
        let brief=m.rpc("tools/list",json!({"_meta":{"agentbridge":{"catalog":"brief"}}})).await?;
        assert!(listed(&brief,"agent_stats").is_some());
        assert!(listed(&brief,"ui_tree").unwrap()["inputSchema"].get("properties").is_none());
        let only=m.rpc("tools/list",json!({"_meta":{"agentbridge":{"only":"ui_tree"}}})).await?;
        assert_eq!(only["tools"].as_array().unwrap().len(),1);
        assert_eq!(only["tools"][0]["inputSchema"]["properties"]["compact"]["type"],"boolean");
        let _=m.call("device_list",json!({})).await?;
        let stats=m.call("agent_stats",json!({"summary":true})).await?;
        assert!(stats["structuredContent"]["summary"].as_str().unwrap().contains("device_list"));
        Ok(())
    }

    #[tokio::test]
    async fn shared_input_sessions_are_private_and_scoped() -> Result<()> {
        let issuer = Issuer::start().await?;
        let gateway = TestGateway::start(&issuer).await?;
        let mcp = Mcp::open(&gateway, issuer.token("owner", "original")?).await?;
        let credential = "a".repeat(64);
        let id = gateway.pair(&mcp, "input fixture", &credential).await?;
        let mut socket = gateway.agent(&id, &credential, json!([])).await?;
        let catalog = mcp.list().await?;
        for tool in TOOLS.iter().filter(|t| t.hold()) {
            assert!(listed(&catalog, tool.name).is_some());
        }
        assert_eq!(
            mcp.call("release_all", json!({"deviceId":id})).await?["structuredContent"]["code"],
            "INVALID_REQUEST"
        );
        let mut tokens = vec![];
        let mut owners = vec![];
        for i in 0..3 {
            let (name, args) = if i == 2 {
                (
                    "release_all",
                    json!({"deviceId":id,"inputSession":tokens[0]}),
                )
            } else {
                (
                    "key_down",
                    json!({"deviceId":id,"key":"F24","expectedForegroundWindowHandle":"0x1234"}),
                )
            };
            let (reply, dispatch) = tokio::join!(mcp.call(name, args), async {
                let frame = next(&mut socket).await?;
                let cmd = &frame["arguments"][0];
                assert!(cmd.get("inputSession").is_none());
                owners.push(cmd["inputOwner"].as_str().unwrap().to_owned());
                send(&mut socket,json!({"type":1,"target":"SubmitResult","arguments":[{"commandId":cmd["commandId"],"success":true,"data":{}}]})).await
            });
            dispatch?;
            tokens.push(
                reply?["structuredContent"]["inputSession"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }
        assert_ne!(owners[0], owners[1]);
        assert_eq!(owners[0], owners[2]);
        assert_eq!(tokens[0], tokens[2]);
        let ui = Uuid::new_v4().to_string();
        let mut keys = vec![];
        for (name,args) in [
            ("session_begin", json!({"deviceId":id})),
            ("window_focus", json!({"deviceId":id,"windowHandle":"0x123","uiSession":ui})),
            ("session_end", json!({"deviceId":id,"uiSession":ui,"restore":"partial","parts":["focus"]})),
        ] {
            assert!(listed(&catalog, name).is_some());
            let (reply,dispatch) = tokio::join!(mcp.call(name,args),async {
                let frame = next(&mut socket).await?;
                let cmd = &frame["arguments"][0];
                keys.push(cmd["inputOwner"].as_str().unwrap().to_owned());
                assert!(cmd["inputExpiry"].is_number());
                assert!(cmd.get("captureExpiry").is_none());
                if name != "session_begin" { assert_eq!(cmd["uiSession"],ui); }
                send(&mut socket,json!({"type":1,"target":"SubmitResult","arguments":[{"commandId":cmd["commandId"],"success":true,"data":{"uiSession":ui}}]})).await
            });
            dispatch?;
            assert_eq!(reply?["structuredContent"]["uiSession"],ui);
        }
        assert!(keys.iter().all(|k| k == &keys[0] && !owners.contains(k)));
        let mixed = json!({"deviceId":id,"windowHandle":"0x123","inputSession":tokens[0],"uiSession":ui});
        assert_eq!(mcp.call("window_focus",mixed).await?["structuredContent"]["code"],"FORBIDDEN");
        Ok(())
    }

    #[tokio::test]
    async fn shared_gateway_pairs_calls_reconnects_and_revokes_over_loopback() -> Result<()> {
        let issuer = Issuer::start().await?;
        let gateway = TestGateway::start(&issuer).await?;
        let probe = format!(
            "{}/hubs/agent?deviceId={}",
            gateway.base.replacen("http://", "ws://", 1),
            "startup-probe"
        );
        let Err(tokio_tungstenite::tungstenite::Error::Http(rejection)) =
            connect_async(probe).await
        else {
            panic!("Readiness probe requires a rejected upgrade");
        };
        assert_eq!(rejection.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(rejection.headers()["agentbridge-agent-route"], "1");
        assert_eq!(rejection.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            gateway
                .http
                .post(format!("{}/mcp", gateway.base))
                .send()
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let mcp = Mcp::open(&gateway, issuer.token("owner", "original")?).await?;
        let other = Mcp::open(&gateway, issuer.token("other", "original")?).await?;
        let credential = "a".repeat(64);
        let id = gateway.pair(&mcp, "local agent", &credential).await?;
        let catalog = json!([definition("fetch-mcp.fetch", "url")]);
        let mut socket = gateway.agent(&id, &credential, catalog.clone()).await?;
        assert!(listed(&mcp.list().await?, "fetch-mcp.fetch").is_some());
        assert!(listed(&other.list().await?, "fetch-mcp.fetch").is_none());
        assert_eq!(
            other
                .call("fetch-mcp.fetch", json!({"deviceId":id,"url":"local"}))
                .await?["structuredContent"]["code"],
            "DEVICE_NOT_FOUND"
        );

        let args = json!({"url":"local"});
        let (reply, first) = tokio::join!(
            mcp.call("fetch-mcp.fetch", args.clone()),
            complete(&mut socket, "fetch-mcp.fetch", &id, args.clone()),
        );
        assert_eq!(reply?["structuredContent"]["deviceId"], id);
        let first = first?;

        let (reply, stopped) = tokio::join!(mcp.call("fetch-mcp.fetch", args.clone()), async {
            let message = next(&mut socket).await?;
            assert_eq!(message["target"], "ReceiveCommand");
            let dispatched = message["arguments"][0]["commandId"]
                .as_str()
                .context("missing command ID")?
                .to_owned();
            send(&mut socket, json!({"type":7})).await?;
            Ok::<_, anyhow::Error>(dispatched)
        });
        assert_eq!(reply?["structuredContent"]["code"], "DEVICE_UNAVAILABLE");
        let stopped = stopped?;
        drop(socket);

        let mut replacement = gateway.agent(&id, &credential, catalog).await?;
        let (reply, second) = tokio::join!(
            mcp.call("fetch-mcp.fetch", args.clone()),
            complete(&mut replacement, "fetch-mcp.fetch", &id, args),
        );
        assert_eq!(reply?["structuredContent"]["deviceId"], id);
        let second = second?;
        assert_ne!(second, first);
        assert_ne!(second, stopped);

        let revoke = mcp
            .call("device_unpair", json!({"pairedDeviceId":id}))
            .await?;
        assert_eq!(revoke["content"][0]["text"], "Windows device unpaired.");
        assert!(listed(&mcp.list().await?, "fetch-mcp.fetch").is_none());
        assert_eq!(
            gateway.device_get("self", &id, &credential).await?.status(),
            StatusCode::UNAUTHORIZED
        );
        assert!(matches!(
            gateway.socket(&id, &credential).await,
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) if response.status() == StatusCode::UNAUTHORIZED
        ));
        assert_eq!(
            mcp.call("fetch-mcp.fetch", json!({"deviceId":id,"url":"local"}))
                .await?["structuredContent"]["code"],
            "DEVICE_NOT_FOUND"
        );
        Ok(())
    }

    #[tokio::test]
    async fn setup_enrollment_and_sample_read_do_not_enable_privileged_tools() -> Result<()> {
        let issuer = Issuer::start().await?;
        let gateway =
            TestGateway::start_with_policy(&issuer, Arc::new(tempfile::tempdir()?), true).await?;
        let enrollment = Mcp::open(
            &gateway,
            issuer.token_with("owner", "original", json!({"scope":"devices:pair"}))?,
        )
        .await?;
        let read = Mcp::open(
            &gateway,
            issuer.token_with("owner", "original", json!({"scope":"files:read"}))?,
        )
        .await?;
        let privileged = Mcp::open(
            &gateway,
            issuer.token_with(
                "owner",
                "original",
                json!({"scope":"files:read files:write dev:execute"}),
            )?,
        )
        .await?;
        assert!(listed(&enrollment.list().await?, "device_pair").is_some());
        assert!(listed(&read.list().await?, "device_pair").is_none());
        assert_eq!(
            read.call("device_pair", json!({"code":"1234567890000000"}))
                .await?["structuredContent"]["code"],
            "FORBIDDEN"
        );
        let credential = "b".repeat(64);
        let id = gateway
            .pair(&enrollment, "Setup device", &credential)
            .await?;
        let mut socket = gateway.agent(&id, &credential, json!([])).await?;
        let list = read.list().await?;
        assert!(listed(&list, "fs_read").is_some());
        assert!(listed(&list, "device_list").is_some());
        assert_eq!(read.devices().await?[0]["online"], true);
        assert_eq!(
            enrollment
                .call("fs_read", json!({"path":"hello.txt"}))
                .await?["structuredContent"]["code"],
            "FORBIDDEN"
        );
        for command in [
            "fs_write",
            "window_list",
            "powershell_exec",
            "fetch-mcp.fetch",
        ] {
            assert!(
                listed(&privileged.list().await?, command).is_none(),
                "{command}"
            );
            assert_eq!(
                privileged.call(command, json!({})).await?["structuredContent"]["code"],
                "FORBIDDEN"
            );
        }
        for path in ["C:/hello.txt", "../hello.txt", "not-the-sample.txt"] {
            assert_eq!(
                read.call("fs_read", json!({"path":path})).await?["structuredContent"]["code"],
                "FORBIDDEN"
            );
        }
        let access_from_another_account = Mcp::open(
            &gateway,
            issuer.token_with("stranger", "original", json!({"scope":"files:read"}))?,
        )
        .await?;
        assert_eq!(
            access_from_another_account
                .call("fs_read", json!({"deviceId":id,"path":"hello.txt"}))
                .await?["structuredContent"]["code"],
            "DEVICE_NOT_FOUND"
        );
        let (response, done) = tokio::join!(
            read.call("fs_read", json!({"path":"hello.txt"})),
            complete_native(&mut socket, &id, "ReadFileCommand"),
        );
        done?;
        assert_eq!(response?["structuredContent"]["deviceId"], id);
        let marker = gateway
            .store_dir
            .path()
            .join(crate::setup::FULL_ACCESS_FILE);
        std::fs::write(&marker, &id)?;
        assert!(listed(&privileged.list().await?, "fs_write").is_some());
        assert!(listed(&privileged.list().await?, "window_list").is_some());
        assert!(listed(&privileged.list().await?, "device_access_invite").is_some());
        assert!(listed(&read.list().await?, "fs_write").is_none());
        assert!(listed(&access_from_another_account.list().await?, "fs_list").is_none());
        let other = Mcp::open(
            &gateway,
            issuer.token_with(
                "stranger",
                "original",
                json!({"scope":"devices:pair files:read files:write dev:execute"}),
            )?,
        )
        .await?;
        let other_id = gateway
            .pair(&other, "Other device", &"c".repeat(64))
            .await?;
        assert!(listed(&other.list().await?, "window_list").is_none());
        assert_eq!(
            other
                .call(
                    "device_access_invite",
                    json!({"deviceId": other_id,"role":"develop"})
                )
                .await?["structuredContent"]["code"],
            "FORBIDDEN"
        );
        let write = json!({"path":"notes.txt","content":"new","createIfMissing":true});
        assert_eq!(
            read.call("fs_write", write.clone()).await?["structuredContent"]["code"],
            "FORBIDDEN"
        );
        let (response, done) = tokio::join!(
            privileged.call("fs_write", write.clone()),
            complete_native(&mut socket, &id, "WriteFileCommand"),
        );
        done?;
        assert_eq!(response?["structuredContent"]["deviceId"], id);
        let invited = privileged
            .call("device_access_invite", json!({"deviceId":id,"role":"read"}))
            .await?;
        let claim = other
            .call(
                "device_access_claim",
                json!({"inviteCode":invited["structuredContent"]["inviteCode"]}),
            )
            .await?;
        let proof = json!({"inviteId":invited["structuredContent"]["inviteId"],"confirmationCode":claim["structuredContent"]["confirmationCode"]});
        assert_eq!(
            other.call("device_access_confirm", proof.clone()).await?["structuredContent"]["code"],
            "FORBIDDEN"
        );
        privileged.call("device_access_confirm", proof).await?;
        assert!(listed(&other.list().await?, "fs_list").is_some());
        assert!(listed(&other.list().await?, "window_list").is_none());
        let mut other_write = write.clone();
        other_write["deviceId"] = json!(id);
        assert_eq!(
            other.call("fs_write", other_write).await?["structuredContent"]["code"],
            "FORBIDDEN"
        );
        std::fs::remove_file(marker)?;
        assert!(listed(&privileged.list().await?, "fs_write").is_none());
        assert!(listed(&other.list().await?, "fs_list").is_none());
        assert_eq!(
            privileged.call("fs_write", write).await?["structuredContent"]["code"],
            "FORBIDDEN"
        );
        Ok(())
    }

    #[tokio::test]
    async fn owner_dev_catalog_is_device_and_scope_bound() -> Result<()> {
        let issuer = Issuer::start().await?;
        let gateway = TestGateway::start(&issuer).await?;
        let all = json!({"scope":"files:read files:write dev:execute"});
        let owner = Mcp::open(
            &gateway,
            issuer.token_with("owner", "original", all.clone())?,
        )
        .await?;
        let member = Mcp::open(&gateway, issuer.token_with("member", "original", all)?).await?;
        let token = "b".repeat(64);
        let id = gateway.pair(&owner, "sandbox", &token).await?;
        let mut socket = gateway.agent(&id, &token, json!([])).await?;
        grant_access(&owner, &member, &id, "read", "member").await?;
        let delegated = member.list().await?;
        let dir = gateway.store_dir.path();
        let marker = dir.join(format!("{id}.owner-dev"));
        std::fs::write(dir.join(format!("{id}.desktop-only")), "")?;
        std::fs::write(&marker, "wrong")?;
        assert_eq!(owner.list().await?["tools"].as_array().unwrap().len(), 30);
        std::fs::write(&marker, &id)?;
        let catalog = owner.list().await?;
        assert_eq!(catalog["tools"].as_array().unwrap().len(), 55);
        for name in DESKTOP_ONLY.iter().chain(OWNER_DEV) {
            assert!(listed(&catalog, name).is_some(), "{name}");
        }
        assert_eq!(delegated, member.list().await?);
        assert!(listed(&delegated, "powershell_exec").is_none());
        assert_eq!(
            member
                .call(
                    "powershell_status",
                    json!({"sessionId":Uuid::new_v4().to_string()})
                )
                .await?["structuredContent"]["code"],
            "FORBIDDEN"
        );
        let limited = Mcp::open(
            &gateway,
            issuer.token_with("owner", "original", json!({"scope":"files:read"}))?,
        )
        .await?;
        let minimal = limited.list().await?;
        assert!(listed(&minimal, "fs_stat").is_some());
        for name in [
            "fs_write",
            "powershell_exec",
            "file_dialog_set_path",
            "git_status",
        ] {
            assert!(listed(&minimal, name).is_none());
            assert_eq!(
                limited.call(name, json!({})).await?["structuredContent"]["code"],
                "FORBIDDEN"
            );
        }
        let (result, sent) = tokio::join!(
            owner.call("fs_stat", json!({"path":"C:/sandbox/synthetic.txt"})),
            complete_native(&mut socket, &id, "StatCommand")
        );
        sent?;
        assert_eq!(result?["structuredContent"]["deviceId"], id);
        std::fs::remove_file(marker)?;
        assert_eq!(
            owner.call("fs_stat", json!({})).await?["structuredContent"]["code"],
            "FORBIDDEN"
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "Requires the paired Windows owner-dev device and SHARED_TEST_ORIGIN"]
    async fn live_owner_device_discovery() -> Result<()> {
        let origin = url::Url::parse(&std::env::var("SHARED_TEST_ORIGIN")?)?;
        let profile = crate::shared_profile::Profile::load()?.expect("paired device");
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let catalog = profile.catalog(&client, &origin).await?;
        assert!(catalog.online);
        assert!(catalog.external.is_empty());
        // The pairing endpoint describes native tools. MCP adds execute separately.
        assert_eq!(catalog.built_in.len(), DESKTOP_ONLY.len() + OWNER_DEV.len());
        for name in DESKTOP_ONLY.iter().chain(OWNER_DEV) {
            assert!(catalog.built_in.iter().any(|item| item == name), "{name}");
        }
        println!("Online, {} native tools including mouse_move", catalog.built_in.len());
        Ok(())
    }

    #[tokio::test]
    async fn desktop_only_catalog_reload() -> Result<()> {
        let issuer = Issuer::start().await?;
        let gateway = TestGateway::start(&issuer).await?;
        let mcp = Mcp::open(&gateway, issuer.token("owner", "original")?).await?;
        let token = "a".repeat(64);
        let id = gateway.pair(&mcp, "first", &token).await?;
        let mut socket = gateway
            .agent(&id, &token, json!([definition("fetch-mcp.fetch", "url")]))
            .await?;
        let marker = gateway.store_dir.path().join(format!("{id}.desktop-only"));
        assert!(listed(&mcp.list().await?, "fetch-mcp.fetch").is_some());
        std::fs::write(&marker, "")?;
        let catalog = mcp.list().await?;
        assert_eq!(DESKTOP_ONLY.len(), 30);
        for name in [
            "screen_click",
            "screen_right_click",
            "screen_double_click",
            "window_click",
            "screen_scroll",
            "mouse_move",
            "window_focus",
            "screen_drag",
            "window_drag",
            "ui_type_text",
            "ui_hotkey",
        ] {
            let schema = &listed(&catalog, name).unwrap()["inputSchema"];
            let option = &schema["properties"]["autoScreenshot"];
            assert!(option.get("default").is_none());
            assert_eq!(
                option["enum"],
                json!(["off", "window", "adaptive", "sheet"])
            );
            assert!(
                !schema["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("autoScreenshot"))
            );
        }
        #[cfg(feature = "dev-live-preview")]
        {
            let uri = &listed(&catalog, "window_screenshot").unwrap()["_meta"]["ui"]["resourceUri"];
            assert_eq!(uri, PREVIEW);
            let ui = mcp.rpc("resources/read", json!({"uri":uri})).await?;
            assert_eq!(ui["contents"][0]["mimeType"], PREVIEW_MIME);
        }
        assert_eq!(
            catalog["tools"].as_array().unwrap().len(),
            DESKTOP_ONLY.len()
        );
        for name in DESKTOP_ONLY {
            assert!(listed(&catalog, name).is_some(), "{name}");
        }
        let denied = Mcp::open(
            &gateway,
            issuer.token_with("owner", "original", json!({"scope":"files:read"}))?,
        )
        .await?;
        let request = json!({"windowHandle":"0x123","autoScreenshot":"window"});
        assert_eq!(
            denied.call("window_focus", request.clone()).await?["structuredContent"]["code"],
            "FORBIDDEN"
        );
        let (reply, sent) = tokio::join!(mcp.call("window_focus", request), async {
            let cmd = next(&mut socket).await?;
            let args = &cmd["arguments"][0];
            assert_eq!(args["commandType"], "WindowFocusCommand");
            assert_eq!(args["autoScreenshot"], "window");
            assert_eq!(args["deviceId"], id);
            send(
                &mut socket,
                json!({"type":1,"target":"SubmitResult","arguments":[{
                    "commandId":args["commandId"],"success":true,"data":{
                        "isForeground":true,"pngBase64":"AQID","feedback":{"status":"captured"}
                    }
                }]}),
            )
            .await
        });
        sent?;
        let response = reply?;
        assert_eq!(response["structuredContent"]["isForeground"], true);
        assert_eq!(response["content"][1]["type"], "image");
        assert_eq!(response["content"][1]["data"], "AQID");
        assert!(response["structuredContent"].get("pngBase64").is_none());
        for off in [false, true] {
            let mut args = json!({"windowHandle":"0x123"});
            if off {
                args["autoScreenshot"] = json!("off");
            }
            let (reply, sent) = tokio::join!(mcp.call("window_focus", args), async {
                let cmd = next(&mut socket).await?;
                let args = &cmd["arguments"][0];
                assert_eq!(args["captureExpiry"].is_u64(), !off);
                assert_eq!(args["screenCaptureGranted"] == true, !off);
                assert_eq!(args["inputOwner"].is_string(), !off);
                assert_eq!(args.get("autoScreenshot").is_some(), off);
                send(&mut socket,json!({"type":1,"target":"SubmitResult","arguments":[{
                    "commandId":args["commandId"],"success":true,"data":{"isForeground":true,"pngBase64":"AQID"}
                }]})).await
            });
            sent?;
            let reply = reply?;
            assert_eq!(
                reply["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c["type"] == "image"),
                !off
            );
        }
        for name in ["fs_read", "fetch-mcp.fetch", "device_unpair"] {
            assert_eq!(
                mcp.call(name, json!({})).await?["structuredContent"]["code"],
                "FORBIDDEN"
            );
        }
        std::fs::remove_file(marker)?;
        assert!(listed(&mcp.list().await?, "fs_read").is_some());
        Ok(())
    }

    #[test]
    fn feedback_preserves_action_and_sends_image_once() {
        let reply = serde_json::to_value(success(
            json!({"clicked":true,"pngBase64":"AQID","feedback":{"status":"captured"}}),
        ))
        .unwrap();
        assert_eq!(reply["structuredContent"]["clicked"], true);
        assert!(reply["structuredContent"].get("pngBase64").is_none());
        assert!(
            !reply["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("AQID")
        );
        assert_eq!(reply["content"][1]["type"], "image");
        assert_eq!(reply["content"][1]["mimeType"], "image/png");
        assert_eq!(reply["content"][1]["data"], "AQID");
        assert_eq!(reply["content"].as_array().unwrap().len(), 2);
        let tool = TOOLS.iter().find(|t| t.name == "ui_hotkey").unwrap();
        for bad in [json!("all"), json!(true), json!(null), json!(1)] {
            assert!(
                tool.validate_local(
                    json!({"windowHandle":"0x12","keys":"A","autoScreenshot":bad})
                        .as_object()
                        .unwrap()
                )
                .is_err()
            );
        }
        assert_eq!(
            TOOLS
                .iter()
                .filter(|t| t.schema()["properties"].get("autoScreenshot").is_some())
                .count(),
            11
        );
    }

    #[tokio::test]
    async fn shared_catalog_and_dispatch_agree_for_two_devices_with_different_contracts()
    -> Result<()> {
        let issuer = Issuer::start().await?;
        let gateway = TestGateway::start(&issuer).await?;
        let mcp = Mcp::open(&gateway, issuer.token("owner", "original")?).await?;
        let first_token = "a".repeat(64);
        let second_token = "b".repeat(64);
        let first = gateway.pair(&mcp, "first", &first_token).await?;
        let second = gateway.pair(&mcp, "second", &second_token).await?;
        let _a = gateway
            .agent(
                &first,
                &first_token,
                json!([
                    definition("fetch-mcp.fetch", "url"),
                    definition("context7.query-docs", "query")
                ]),
            )
            .await?;
        let mut b = gateway
            .agent(
                &second,
                &second_token,
                json!([
                    definition("fetch-mcp.fetch", "resource"),
                    definition("memory.read_graph", "format")
                ]),
            )
            .await?;
        let ambiguous = mcp.list().await?;
        assert!(listed(&ambiguous, "fetch-mcp.fetch").is_none());
        assert!(listed(&ambiguous, "context7.query-docs").is_some());
        assert!(listed(&ambiguous, "memory.read_graph").is_some());
        assert_eq!(
            mcp.call(
                "fetch-mcp.fetch",
                json!({"deviceId":second,"resource":"local"})
            )
            .await?["structuredContent"]["code"],
            "INVALID_REQUEST"
        );
        let default = mcp
            .call(
                "device_set_default",
                json!({"pairedDeviceId":first.clone()}),
            )
            .await?;
        assert_eq!(
            default["content"][0]["text"],
            "Default Windows device updated."
        );
        let catalog = mcp.list().await?;
        assert_eq!(
            listed(&catalog, "fetch-mcp.fetch").unwrap()["inputSchema"]["required"],
            json!(["url"])
        );
        assert!(listed(&catalog, "context7.query-docs").is_some());
        assert!(listed(&catalog, "memory.read_graph").is_some());
        let mismatch = mcp
            .call("fetch-mcp.fetch", json!({"deviceId":second,"url":"local"}))
            .await?;
        assert_eq!(mismatch["structuredContent"]["code"], "INVALID_REQUEST");
        assert!(
            timeout(Duration::from_millis(30), next(&mut b))
                .await
                .is_err()
        );

        let memory_args = json!({"format":"json"});
        let (reply, dispatched) = tokio::join!(
            mcp.call(
                "memory.read_graph",
                json!({"deviceId":second,"format":"json"})
            ),
            complete(&mut b, "memory.read_graph", &second, memory_args),
        );
        dispatched?;
        assert_eq!(reply?["structuredContent"]["deviceId"], second);

        mcp.call("device_set_default", json!({"pairedDeviceId":second}))
            .await?;
        let catalog = mcp.list().await?;
        assert_eq!(
            listed(&catalog, "fetch-mcp.fetch").unwrap()["inputSchema"]["required"],
            json!(["resource"])
        );
        let (reply, dispatched) = tokio::join!(
            mcp.call(
                "fetch-mcp.fetch",
                json!({"deviceId":second,"resource":"local"})
            ),
            complete(
                &mut b,
                "fetch-mcp.fetch",
                &second,
                json!({"resource":"local"})
            ),
        );
        dispatched?;
        assert_eq!(reply?["structuredContent"]["deviceId"], second);
        Ok(())
    }

    #[tokio::test]
    async fn expired_token_challenges_and_fresh_tokens_remain_bound_to_their_own_account()
    -> Result<()> {
        let issuer = Issuer::start().await?;
        let gateway = TestGateway::start(&issuer).await?;
        let email = json!({"email":"same-address@example.test","email_verified":true});
        let owner = Mcp::open(
            &gateway,
            issuer.token_with("google-oauth2|owner", "original", email.clone())?,
        )
        .await?;
        let other = Mcp::open(
            &gateway,
            issuer.token_with("auth0|other", "original", email)?,
        )
        .await?;
        let credential = "a".repeat(64);
        let id = gateway.pair(&owner, "DINER", &credential).await?;
        let paired_status = gateway
            .device_get("self", &id, &credential)
            .await?
            .error_for_status()?;
        assert_eq!(paired_status.headers()[header::CACHE_CONTROL], "no-store");
        let paired_status = paired_status.json::<Value>().await?;
        assert_eq!(paired_status["account"]["subject"], "google-oauth2|owner");
        assert_eq!(
            paired_status["account"]["email"],
            "same-address@example.test"
        );
        assert_eq!(
            gateway
                .device_get("self", &id, &"b".repeat(64))
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let _socket = gateway
            .agent(
                &id,
                &credential,
                json!([definition("fetch-mcp.fetch", "url")]),
            )
            .await?;
        assert_eq!(other.devices().await?, json!([]));
        assert_eq!(
            other.call("device_status", json!({})).await?["structuredContent"]["code"],
            "NO_PAIRED_DEVICE"
        );
        assert_eq!(
            other.call("device_status", json!({"deviceId":id})).await?["structuredContent"]["code"],
            "DEVICE_NOT_FOUND"
        );

        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
        let anonymous = gateway.http.post(&owner.url).json(&request).send().await?;
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
        assert!(
            !anonymous.headers()[header::WWW_AUTHENTICATE]
                .to_str()?
                .contains("error=")
        );
        let now = jsonwebtoken::get_current_timestamp();
        for claims in [
            json!({"exp":now - 300}),
            json!({"aud":"https://wrong-audience.test/"}),
            json!({"iss":"https://wrong-issuer.test/"}),
            json!({"gty":"client-credentials"}),
        ] {
            let rejected = Mcp::with_token(
                &gateway,
                issuer.token_with("google-oauth2|owner", "original", claims)?,
            )
            .post(request.clone())
            .await?;
            assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
            assert!(
                rejected.headers()[header::WWW_AUTHENTICATE]
                    .to_str()?
                    .contains("error=\"invalid_token\"")
            );
            assert_eq!(
                rejected.headers()[header::CACHE_CONTROL],
                "private, no-store"
            );
        }

        let renewed = Mcp::with_token(
            &gateway,
            issuer.token_with(
                "google-oauth2|owner",
                "original",
                json!({"exp":now+3600,"email":"changed@example.test"}),
            )?,
        );
        let catalog = renewed.post(request).await?.error_for_status()?;
        assert_eq!(
            catalog.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        assert!(
            catalog
                .headers()
                .get_all(header::VARY)
                .iter()
                .any(|value| value == "Authorization")
        );
        assert!(listed(&catalog.json::<Value>().await?["result"], "fetch-mcp.fetch").is_some());
        assert_eq!(renewed.devices().await?[0]["deviceId"], id);
        assert!(listed(&other.list().await?, "fetch-mcp.fetch").is_none());

        let read_only = Mcp::with_token(
            &gateway,
            issuer.token_with(
                "google-oauth2|owner",
                "original",
                json!({"scope":"files:read"}),
            )?,
        );
        assert!(listed(&read_only.list().await?, "fetch-mcp.fetch").is_none());
        assert_eq!(
            read_only.call("device_list", json!({})).await?["structuredContent"]["code"],
            "FORBIDDEN"
        );
        Ok(())
    }

    #[tokio::test]
    async fn short_token_refresh_fixture_rotates_and_keeps_paired_owner() -> Result<()> {
        let issuer = Issuer::start().await?;
        let gateway =
            TestGateway::start_with_policy(&issuer, Arc::new(tempfile::tempdir()?), true).await?;
        let scope = crate::setup::FULL_SCOPES.join(" ");
        let owner_claims = json!({"scope": scope});
        let owner = Mcp::open(
            &gateway,
            issuer.token_with("owner", "original", owner_claims.clone())?,
        )
        .await?;
        let device = gateway
            .pair(&owner, "Refresh fixture", &"a".repeat(64))
            .await?;
        let public = url::Url::parse("https://agentbridge.test/")?;
        let metadata_path = ".well-known/oauth-protected-resource/mcp";
        let metadata: Value = gateway
            .http
            .get(format!("{}/{metadata_path}", gateway.base))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(
            metadata,
            json!({
                "resource": public.join("mcp")?.as_str(),
                "authorization_servers": [issuer.url()],
                "scopes_supported": crate::setup::FULL_SCOPES,
            })
        );
        let metadata_url = public.join(metadata_path)?;
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
        let anonymous = gateway.http.post(&owner.url).json(&request).send().await?;
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
        assert!(crate::setup::oauth_challenge_matches(
            anonymous.headers()[header::WWW_AUTHENTICATE].to_str()?,
            &metadata_url,
        ));

        let now = jsonwebtoken::get_current_timestamp();
        let expired = issuer.token_with(
            "owner",
            "original",
            json!({
                "iat": now - 92, "exp": now - 90, "scope": scope,
            }),
        )?;
        let rejected = Mcp::with_token(&gateway, expired).post(request).await?;
        assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
        let challenge = rejected.headers()[header::WWW_AUTHENTICATE].to_str()?;
        assert!(crate::setup::oauth_challenge_matches(
            challenge,
            &metadata_url
        ));
        assert!(challenge.contains("error=\"invalid_token\""));

        // The OAuth client exchanges the refresh token with its issuer, not with the Gateway.
        let mut claims = owner_claims;
        claims["iat"] = json!(now);
        claims["exp"] = json!(now + 5);
        let access = issuer.token_with("owner", "original", claims)?;
        let state = Arc::new(Mutex::new(Some("first-refresh")));
        let endpoint = Router::new().route("/oauth/token", post(move |body: axum::body::Bytes| {
            let state = state.clone();
            let access = access.clone();
            async move {
                let form: BTreeMap<_, _> = url::form_urlencoded::parse(&body).collect();
                if form.get("client_id").map(|value| value.as_ref()) != Some("fixture-client")
                    || form.get("grant_type").map(|value| value.as_ref()) != Some("refresh_token")
                {
                    return (StatusCode::BAD_REQUEST, Json(json!({"error":"invalid_request"})));
                }
                let presented = form.get("refresh_token").map(|value| value.as_ref());
                let mut current = state.lock().unwrap();
                if presented.is_some() && *current == presented {
                    let rotated = if presented == Some("first-refresh") { "second-refresh" } else { "third-refresh" };
                    *current = Some(rotated);
                    return (StatusCode::OK, Json(json!({
                        "access_token": access, "refresh_token": rotated, "expires_in": 5, "token_type": "Bearer",
                    })));
                }
                *current = None;
                (StatusCode::BAD_REQUEST, Json(json!({"error":"invalid_grant"})))
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/oauth/token", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await });
        let refresh = |token| {
            gateway
                .http
                .post(&url)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(format!(
                    "grant_type=refresh_token&client_id=fixture-client&refresh_token={token}"
                ))
        };
        let renewed: Value = refresh("first-refresh")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(renewed["expires_in"], 5);
        let rotated = renewed["refresh_token"]
            .as_str()
            .context("fixture returned no rotation")?;
        assert_ne!(rotated, "first-refresh");
        let renewed = Mcp::open(
            &gateway,
            renewed["access_token"]
                .as_str()
                .context("fixture token missing")?
                .into(),
        )
        .await?;
        assert_eq!(renewed.devices().await?[0]["deviceId"], device);
        let reused = refresh("first-refresh").send().await?;
        assert_eq!(reused.status(), StatusCode::BAD_REQUEST);
        assert_eq!(reused.json::<Value>().await?["error"], "invalid_grant");
        assert_eq!(
            refresh(rotated).send().await?.json::<Value>().await?["error"],
            "invalid_grant"
        );
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn gateway_restart_preserves_pairing_and_agent_reconnect_restores_the_live_catalog()
    -> Result<()> {
        let issuer = Issuer::start().await?;
        let mut gateway = TestGateway::start(&issuer).await?;
        let token = issuer.token("owner", "original")?;
        let mcp = Mcp::open(&gateway, token.clone()).await?;
        let credential = "c".repeat(64);
        let id = gateway.pair(&mcp, "DINER", &credential).await?;
        let catalog = json!([definition("fetch-mcp.fetch", "url")]);
        let socket = gateway.agent(&id, &credential, catalog.clone()).await?;
        assert_eq!(mcp.devices().await?[0]["online"], true);
        assert!(listed(&mcp.list().await?, "fetch-mcp.fetch").is_some());

        let store = gateway.store_dir.clone();
        gateway.server.abort();
        assert!((&mut gateway.server).await.unwrap_err().is_cancelled());
        drop(socket);
        drop(gateway);

        let gateway = TestGateway::start_with_store(&issuer, store).await?;
        let mcp = Mcp::open(&gateway, token).await?;
        let offline = mcp.devices().await?;
        assert_eq!(offline[0]["deviceId"], id);
        assert_eq!(offline[0]["online"], false);
        assert_eq!(
            mcp.call("device_status", json!({})).await?["structuredContent"]["code"],
            "NO_ACTIVE_DEVICE"
        );
        assert_eq!(
            mcp.call("device_status", json!({"deviceId":id})).await?["structuredContent"]["online"],
            false
        );
        assert!(listed(&mcp.list().await?, "fetch-mcp.fetch").is_none());

        let mut agent = gateway.agent(&id, &credential, catalog).await?;
        assert_eq!(mcp.devices().await?[0]["online"], true);
        assert!(listed(&mcp.list().await?, "fetch-mcp.fetch").is_some());
        for explicit in [true, false, true, false, true] {
            let listed_id = mcp.devices().await?[0]["deviceId"].clone();
            assert_eq!(listed_id, id);
            let args = json!({"url":"local"});
            let mut request = args.clone();
            if explicit {
                request["deviceId"] = listed_id;
            }
            let (reply, dispatched) = tokio::join!(
                mcp.call("fetch-mcp.fetch", request),
                complete(&mut agent, "fetch-mcp.fetch", &id, args),
            );
            dispatched?;
            assert_eq!(reply?["structuredContent"]["deviceId"], id);
        }
        Ok(())
    }

    async fn grant_access(
        owner: &Mcp,
        member: &Mcp,
        device: &str,
        role: &str,
        subject: &str,
    ) -> Result<String> {
        let invite = owner
            .call(
                "device_access_invite",
                json!({"deviceId":device,"role":role}),
            )
            .await?;
        let invite = &invite["structuredContent"];
        let claim = member
            .call(
                "device_access_claim",
                json!({"inviteCode":invite["inviteCode"]}),
            )
            .await?;
        let proof = &claim["structuredContent"]["confirmationCode"];
        assert!(valid_hex(
            proof.as_str().context("missing confirmation code")?,
            32
        ));
        let pending = owner
            .call("device_access_list", json!({"deviceId":device}))
            .await?;
        assert_eq!(
            pending["structuredContent"]["pendingInvitations"][0]["claimedAccount"]["Subject"],
            subject
        );
        assert!(
            pending["structuredContent"]["pendingInvitations"][0]
                .get("confirmationCode")
                .is_none()
        );
        assert!(
            !member
                .devices()
                .await?
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["deviceId"] == device)
        );
        let approval = json!({"inviteId":invite["inviteId"],"confirmationCode":proof});
        assert_eq!(
            member
                .call("device_access_confirm", approval.clone())
                .await?["structuredContent"]["code"],
            "INVITATION_UNAVAILABLE"
        );
        let granted = owner
            .call("device_access_confirm", approval.clone())
            .await?;
        assert_eq!(granted["structuredContent"]["role"], role);
        assert_eq!(
            owner.call("device_access_confirm", approval).await?["structuredContent"]["code"],
            "INVITATION_UNAVAILABLE"
        );
        assert_eq!(
            member
                .call(
                    "device_access_claim",
                    json!({"inviteCode":invite["inviteCode"]})
                )
                .await?["structuredContent"]["code"],
            "INVITATION_UNAVAILABLE"
        );
        Ok(granted["structuredContent"]["grantId"]
            .as_str()
            .context("missing grant ID")?
            .to_owned())
    }

    async fn complete_native(socket: &mut Socket, id: &str, command_type: &str) -> Result<()> {
        let call = next(socket).await?;
        assert_eq!(call["target"], "ReceiveCommand");
        let command = &call["arguments"][0];
        assert_eq!(command["deviceId"], id);
        assert_eq!(command["commandType"], command_type);
        send(
            socket,
            json!({"type":1,"target":"SubmitResult","arguments":[{
                "commandId":command["commandId"],"success":true,"data":{"deviceId":id}
            }]}),
        )
        .await
    }

    #[tokio::test]
    async fn owner_grants_are_account_scoped_and_survive_gateway_restart() -> Result<()> {
        const ALL: &str = "files:read files:write dev:execute";
        let issuer = Issuer::start().await?;
        let mut gateway = TestGateway::start(&issuer).await?;
        let owner_token = issuer.token_with("owner", "original", json!({"scope":ALL}))?;
        let member_token = issuer.token_with("member", "original", json!({"scope":ALL}))?;
        let owner = Mcp::open(&gateway, owner_token.clone()).await?;
        let member = Mcp::open(&gateway, member_token.clone()).await?;
        let outsider = Mcp::open(&gateway, issuer.token("outsider", "original")?).await?;
        let device_token = "d".repeat(64);
        let id = gateway.pair(&owner, "DINER", &device_token).await?;
        let other_id = gateway
            .pair(&owner, "owner's other computer", &"e".repeat(64))
            .await?;
        owner
            .call("device_set_default", json!({"pairedDeviceId":other_id}))
            .await?;
        let catalog = json!([definition("fetch-mcp.fetch", "url")]);
        let mut socket = gateway.agent(&id, &device_token, catalog.clone()).await?;

        let role_to_revoke = grant_access(&owner, &member, &id, "read", "member").await?;
        assert_eq!(outsider.devices().await?, json!([]));
        assert!(listed(&outsider.list().await?, "fs_read").is_none());
        assert_eq!(
            outsider
                .call("fs_read", json!({"deviceId":id,"path":"C:/fixture.txt"}))
                .await?["structuredContent"]["code"],
            "DEVICE_NOT_FOUND"
        );
        assert_eq!(
            member
                .call(
                    "device_access_invite",
                    json!({"deviceId":id,"role":"develop"})
                )
                .await?["structuredContent"]["code"],
            "DEVICE_NOT_FOUND"
        );
        assert_eq!(
            member
                .call("device_unpair", json!({"pairedDeviceId":id}))
                .await?["structuredContent"]["code"],
            "DEVICE_NOT_FOUND"
        );
        assert_eq!(
            member
                .call(
                    "device_access_revoke",
                    json!({"deviceId":id,"grantId":role_to_revoke})
                )
                .await?["structuredContent"]["code"],
            "GRANT_NOT_FOUND"
        );

        member
            .call("device_set_default", json!({"pairedDeviceId":id}))
            .await?;
        assert_eq!(member.devices().await?[0]["isDefault"], true);
        assert_eq!(member.devices().await?[0]["isOwner"], false);
        assert_eq!(
            owner
                .devices()
                .await?
                .as_array()
                .unwrap()
                .iter()
                .find(|d| d["isDefault"] == true)
                .unwrap()["deviceId"],
            other_id
        );
        let visible = member.list().await?;
        assert!(listed(&visible, "fs_read").is_some());
        assert!(listed(&visible, "fs_write").is_none());
        assert!(listed(&visible, "fetch-mcp.fetch").is_none());
        let write = json!({"path":"C:/fixture.txt","content":"fixture"});
        assert_eq!(
            member.call("fs_write", write.clone()).await?["structuredContent"]["code"],
            "FORBIDDEN"
        );
        assert_eq!(
            member
                .call("fetch-mcp.fetch", json!({"deviceId":id,"url":"fixture"}))
                .await?["structuredContent"]["code"],
            "FORBIDDEN"
        );
        let (read, sent) = tokio::join!(
            member.call("fs_read", json!({"path":"C:/fixture.txt"})),
            complete_native(&mut socket, &id, "ReadFileCommand"),
        );
        sent?;
        assert_eq!(read?["structuredContent"]["deviceId"], id);

        let store = gateway.store_dir.clone();
        gateway.server.abort();
        assert!((&mut gateway.server).await.unwrap_err().is_cancelled());
        drop(socket);
        drop(gateway);
        let gateway = TestGateway::start_with_store(&issuer, store).await?;
        let owner = Mcp::open(&gateway, owner_token).await?;
        let member = Mcp::open(&gateway, member_token).await?;
        assert_eq!(member.devices().await?[0]["isDefault"], true);
        assert_eq!(member.devices().await?[0]["online"], false);
        let mut socket = gateway.agent(&id, &device_token, catalog).await?;
        let revoke = |grant_id: &str| json!({"deviceId":id,"grantId":grant_id});
        assert_eq!(
            owner
                .call("device_access_revoke", revoke(&role_to_revoke))
                .await?["content"][0]["text"],
            "Device access revoked."
        );
        assert_eq!(member.devices().await?, json!([]));

        let writer = grant_access(&owner, &member, &id, "write", "member").await?;
        assert_eq!(member.devices().await?[0]["isDefault"], false);
        assert!(listed(&member.list().await?, "fs_write").is_some());
        let (written, sent) = tokio::join!(
            member.call("fs_write", write.clone()),
            complete_native(&mut socket, &id, "WriteFileCommand"),
        );
        sent?;
        assert_eq!(written?["structuredContent"]["deviceId"], id);
        let less_scope = Mcp::open(
            &gateway,
            issuer.token_with("member", "original", json!({"scope":"files:read"}))?,
        )
        .await?;
        assert_eq!(less_scope.devices().await?[0]["deviceId"], id);
        assert!(listed(&less_scope.list().await?, "fs_write").is_none());
        assert_eq!(
            less_scope.call("fs_write", write).await?["structuredContent"]["code"],
            "FORBIDDEN"
        );
        owner.call("device_access_revoke", revoke(&writer)).await?;

        let developer = grant_access(&owner, &member, &id, "develop", "member").await?;
        assert!(listed(&member.list().await?, "fetch-mcp.fetch").is_some());
        let args = json!({"url":"fixture"});
        let (done, dispatched) = tokio::join!(
            member.call("fetch-mcp.fetch", args.clone()),
            complete(&mut socket, "fetch-mcp.fetch", &id, args),
        );
        dispatched?;
        assert_eq!(done?["structuredContent"]["deviceId"], id);
        owner
            .call("device_access_revoke", revoke(&developer))
            .await?;
        assert!(listed(&member.list().await?, "fetch-mcp.fetch").is_none());
        assert_eq!(
            member.call("device_status", json!({"deviceId":id})).await?["structuredContent"]["code"],
            "DEVICE_NOT_FOUND"
        );
        assert_eq!(
            owner.call("device_status", json!({"deviceId":id})).await?["structuredContent"]["online"],
            true
        );
        assert!(listed(&owner.list().await?, "fetch-mcp.fetch").is_some());
        Ok(())
    }

    #[tokio::test]
    async fn signing_key_outage_does_not_trigger_an_oauth_challenge() -> Result<()> {
        let issuer = Issuer::start().await?;
        let gateway = TestGateway::start(&issuer).await?;
        let original = Mcp::open(&gateway, issuer.token("owner", "original")?).await?;
        let credential = "d".repeat(64);
        let device = gateway.pair(&original, "DINER", &credential).await?;
        let _agent = gateway
            .agent(
                &device,
                &credential,
                json!([definition("fetch-mcp.fetch", "url")]),
            )
            .await?;
        let renewed = Mcp::with_token(&gateway, issuer.token("owner", "rotated")?);
        let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
        issuer.set_jwks(&["original", "rotated"], false);
        for _ in 0..2 {
            let response = renewed.post(list.clone()).await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()[header::RETRY_AFTER], "10");
            assert!(!response.headers().contains_key(header::WWW_AUTHENTICATE));
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "private, no-store"
            );
        }
        assert_eq!(original.devices().await?[0]["deviceId"], device);

        issuer.set_jwks(&["original", "rotated"], true);
        sleep(RETRY_INTERVAL).await;
        assert_eq!(renewed.devices().await?[0]["deviceId"], device);
        assert!(listed(&renewed.list().await?, "fetch-mcp.fetch").is_some());

        let unknown = Mcp::with_token(&gateway, issuer.token("owner", "not-published")?);
        let rejected = unknown.post(list).await?;
        assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
        assert!(
            rejected.headers()[header::WWW_AUTHENTICATE]
                .to_str()?
                .contains("error=\"invalid_token\"")
        );
        Ok(())
    }
}
