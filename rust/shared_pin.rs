//! Opt-in local authorization server for one paired desktop. No changes to Auth0.
use super::*;
use axum::{
    extract::RawQuery,
    response::{Html, Redirect},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;

#[path = "pin_panel.rs"]
mod panel;

const ACCESS_TTL: u64 = 900;
const MONTH: u64 = 30 * 24 * 3600;
fn access_ttl() -> u64 {
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("AGENTBRIDGE_PIN_TEST_ACCESS_SECS")
        && let Ok(secs) = v.parse::<u64>()
        && (15..=ACCESS_TTL).contains(&secs)
    {
        return secs;
    }
    ACCESS_TTL
}
const SCOPES_PIN: &str = "dev:execute offline_access";
type Fields = BTreeMap<String, String>;
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn random() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}
fn digest(s: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(s.as_bytes()))
}
fn eq(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}
fn fail(reason: &'static str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error":reason}))).into_response()
}
fn storage() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error":"temporarily_unavailable"})),
    )
        .into_response()
}
fn fields(body: &str) -> Option<Fields> {
    if body.len() > 8192 {
        return None;
    }
    let mut args = Fields::new();
    for (k, v) in url::form_urlencoded::parse(body.as_bytes()) {
        if args.insert(k.into_owned(), v.into_owned()).is_some() {
            return None;
        }
    }
    Some(args)
}
fn get_arg<'a>(f: &'a Fields, key: &str) -> &'a str {
    f.get(key).map(String::as_str).unwrap_or_default()
}
fn form(headers: &HeaderMap, body: &str) -> Option<Fields> {
    let mime = headers
        .get(header::CONTENT_TYPE)?
        .to_str()
        .ok()?
        .split(';')
        .next()?
        .trim();
    if mime != "application/x-www-form-urlencoded" {
        return None;
    }
    fields(body)
}
const AGY_CALLBACK: &str = "https://antigravity.google/oauth-callback";
const MUSE_CALLBACK: &str = "https://agent.meta.ai/api/hatch/oauth/callback";
const GEMINI_CALLBACK: &str =
    "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-0e2e16a0a43af2e1318b2dee";
const DINER_GEMINI_CALLBACK: &str =
    "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-d880d02919aca58996134e03";
const GEMINI_CALLBACKS: &[&str] = &[
    GEMINI_CALLBACK,
    DINER_GEMINI_CALLBACK,
    "https://oauth-redirect-sandbox.googleusercontent.com/r/user_bound_custom-mcp-0e2e16a0a43af2e1318b2dee",
    "https://oauth-redirect-test.googleusercontent.com/r/user_bound_custom-mcp-0e2e16a0a43af2e1318b2dee",
    "https://oauth-redirect.googleusercontent.com/a/user_bound_custom-mcp-0e2e16a0a43af2e1318b2dee",
    "https://oauth-redirect-sandbox.googleusercontent.com/a/user_bound_custom-mcp-0e2e16a0a43af2e1318b2dee",
    "https://oauth-redirect-test.googleusercontent.com/a/user_bound_custom-mcp-0e2e16a0a43af2e1318b2dee",
];
// Codex CLI 0.180 registers /callback with an optional 12-character URL-safe
// path token. Match raw text to reject URL-parser aliases, escapes and userinfo.
fn loopback(uri: &str) -> Option<(&str, &str)> {
    let (host, rest) = ["127.0.0.1", "[::1]"].into_iter().find_map(|host| {
        Some((
            host,
            uri.strip_prefix("http://")?
                .strip_prefix(host)?
                .strip_prefix(':')?,
        ))
    })?;
    let (port, path) = rest.split_once('/')?;
    if path != "callback" {
        let suffix = path.strip_prefix("callback/")?;
        if suffix.len() != 12
            || !suffix
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return None;
        }
    }
    let number = port.parse::<u16>().ok()?;
    (number != 0 && number != 80 && number.to_string() == port).then_some((host, path))
}
fn registered_redirect(registered: &str, actual: &str) -> bool {
    registered == actual
        || loopback(registered)
            .zip(loopback(actual))
            .is_some_and(|(a, b)| a == b)
}

fn client_label(uri: &str) -> &'static str {
    if loopback(uri).is_some() {
        "Local CLI (loopback)"
    } else if uri == AGY_CALLBACK {
        "Antigravity"
    } else if uri == MUSE_CALLBACK {
        "Muse"
    } else if crate::setup::google_redirect(uri) {
        "Gemini"
    } else {
        "ChatGPT"
    }
}
fn callback(uri: &str) -> bool {
    if !cfg!(debug_assertions) {
        return uri == AGY_CALLBACK || uri == MUSE_CALLBACK || GEMINI_CALLBACKS.contains(&uri);
    }
    uri == "https://chatgpt.com/connector_platform_oauth_redirect"
        || uri == AGY_CALLBACK
        || uri == MUSE_CALLBACK
        || GEMINI_CALLBACKS.contains(&uri)
        || uri
            .strip_prefix("https://chatgpt.com/connector/oauth/")
            .is_some_and(|s| {
                (1..=200).contains(&s.len())
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
}
#[derive(Clone, Serialize, Deserialize)]
struct Client {
    registered: u64,
    approved: bool,
    redirects: Vec<String>,
    method: String,
    secret_hash: String,
}
#[derive(Clone, Serialize, Deserialize)]
struct Family {
    audit_id: String,
    client: String,
    access: String,
    exp: u64,
    refresh: String,
    until: u64,
    used: Vec<String>,
    scope: String,
}
#[derive(Clone, Serialize, Deserialize)]
struct Vault {
    binding: String,
    clients: BTreeMap<String, Client>,
    sessions: Vec<Family>,
}
struct Flow {
    batch_disclosed: bool,
    client: String,
    redirect: String,
    challenge: String,
    state: String,
    scope: String,
    nonce: String,
    pin: Zeroizing<String>,
    attempts: u8,
    end: Instant,
}
struct Runtime {
    registrations: (Instant, u32),
    vault: Vault,
    pending: Option<Flow>,
    codes: BTreeMap<String, Flow>,
}
pub(super) struct Service {
    gateway: Arc<Gateway>,
    origin: String,
    resource: String,
    device: String,
    owner: Owner,
    path: PathBuf,
    state: Mutex<Runtime>,
}
impl Service {
    fn accepts_redirect(&self, uri: &str) -> bool {
        if loopback(uri).is_some() {
            return true;
        }
        if self.gateway.auth.is_some() {
            return callback(uri);
        }
        uri == AGY_CALLBACK || uri == MUSE_CALLBACK || uri == "https://chatgpt.com/connector_platform_oauth_redirect"
            || crate::setup::approved_redirect(&self.path.with_file_name("redirects.json"), uri)
    }
    pub(super) fn open(gateway: Arc<Gateway>, public: &url::Url, id: &str) -> Result<Arc<Self>> {
        ensure!(device_id_valid(id), "Invalid PIN device ID");
        let owner = gateway
            .store
            .lock()
            .unwrap()
            .paired_owner(id)
            .context("Pair the PIN device first")?;
        if gateway.auth.is_none() {
            ensure!(owner.issuer == crate::setup::LOCAL_OWNER && !gateway.setup_read_only,
                "Local owner approval required");
        }
        let origin = public.origin().ascii_serialization();
        let resource = format!("{origin}/pin/mcp");
        let binding = digest(&serde_json::to_string(&(&resource, id, &owner))?);
        let path = gateway
            .setup_access
            .with_file_name(format!("{id}.pin.dpapi"));
        let vault: Vault = if path.try_exists()? {
            ensure!(
                fs::metadata(&path)?.len() < 16 * 1024 * 1024,
                "PIN database too large"
            );
            serde_json::from_slice(&crate::shared_profile::dpapi(fs::read(&path)?, false)?)?
        } else {
            Vault {
                binding: binding.clone(),
                clients: BTreeMap::new(),
                sessions: vec![],
            }
        };
        ensure!(vault.binding == binding, "PIN identity or resource changed");
        let service = Arc::new(Self {
            gateway,
            origin,
            resource,
            device: id.into(),
            owner,
            path,
            state: Mutex::new(Runtime {
                registrations: (Instant::now(), 0),
                vault,
                pending: None,
                codes: BTreeMap::new(),
            }),
        });
        ensure!(
            service.allowed(),
            "PIN requires desktop-only and local device approval"
        );
        Ok(service)
    }
    fn consent_current(&self, flow: &Flow) -> bool {
        !flow.scope.split_ascii_whitespace().any(|s| s == "files:write")
            || (self.gateway.development_enabled(&self.device)
                && execution_enabled(&self.path) == flow.batch_disclosed)
    }
    fn scopes(&self) -> &'static str {
        if self.gateway.development_enabled(&self.device) {
            "dev:execute files:read files:write offline_access"
        } else {
            SCOPES_PIN
        }
    }
    fn allowed(&self) -> bool {
        self.gateway
            .setup_access
            .with_file_name(format!("{}.desktop-only", self.device))
            .is_file()
            && self.gateway.restricted_owner(&self.owner, &self.device)
            && (!self.gateway.setup_read_only
                || self.gateway.full_access_device().as_ref() == Some(&self.device))
    }
    // The Shared store lock ensures a single process. Commit before returning either new credential.
    fn commit(&self, r: &mut Runtime, mut v: Vault) -> Result<()> {
        v.sessions.retain(|f| f.until > now());
        let bytes = crate::shared_profile::dpapi(serde_json::to_vec(&v)?, true)?;
        ensure!(bytes.len() < 16 * 1024 * 1024, "PIN database full");
        let mut temp = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(&self.path)?;
        r.vault = v;
        Ok(())
    }
    fn revoke_all(&self) -> Result<()> {
        let mut r = self.state.lock().unwrap();
        r.pending = None;
        r.codes.clear();
        let mut v = r.vault.clone();
        v.sessions.clear();
        self.commit(&mut r, v)
    }
    pub(super) fn panel(self: &Arc<Self>) -> Result<()> {
        panel::start(self.clone())
    }
    pub(super) fn ipc_call(cmd: &str) -> Result<Value> {
        panel::ipc_call(cmd)
    }
    pub(super) fn routes(self: &Arc<Self>, public: &url::Url) -> Router {
        let mcp = Router::new()
            .route_service("/pin/mcp", mcp_service(self.gateway.clone(), public))
            .route_layer(middleware::from_fn_with_state(self.clone(), protect));
        Router::new()
            .route(
                "/.well-known/oauth-protected-resource/pin/mcp",
                get(resource_info),
            )
            .route("/.well-known/oauth-authorization-server", get(discovery))
            .route("/pin/register", post(register))
            .route("/pin/authorize", get(authorize))
            .route("/pin/approve", post(approve))
            .route("/pin/token", post(exchange))
            .route("/pin/revoke", post(revoke))
            .layer(DefaultBodyLimit::max(8192))
            .with_state(self.clone())
            .merge(mcp)
            .layer(middleware::from_fn(no_cache))
    }
}
async fn no_cache(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'; base-uri 'none'"),
    );
    res
}
async fn resource_info(State(s): State<Arc<Service>>) -> Json<Value> {
    Json(
        json!({"resource":s.resource,"authorization_servers":[s.origin],"scopes_supported":s.scopes().split_ascii_whitespace().collect::<Vec<_>>()}),
    )
}
async fn discovery(State(s): State<Arc<Service>>) -> Json<Value> {
    let o = &s.origin;
    Json(
        json!({"issuer":o,"authorization_endpoint":format!("{o}/pin/authorize"),"token_endpoint":format!("{o}/pin/token"),
        "registration_endpoint":format!("{o}/pin/register"),"revocation_endpoint":format!("{o}/pin/revoke"),
        "scopes_supported":s.scopes().split_ascii_whitespace().collect::<Vec<_>>(),"grant_types_supported":["authorization_code","refresh_token"],
        "token_endpoint_auth_methods_supported":["none","client_secret_post","client_secret_basic"],
        "revocation_endpoint_auth_methods_supported":["none","client_secret_post","client_secret_basic"],
        "response_types_supported":["code"],"code_challenge_methods_supported":["S256"],
        "authorization_response_iss_parameter_supported":true}),
    )
}
async fn protect(State(s): State<Arc<Service>>, mut req: Request, next: Next) -> Response {
    let token = bearer(req.headers());
    let verified = token
        .filter(|t| t.len() == 43 && s.allowed())
        .and_then(|t| {
            let hash = digest(t);
            let state = s.state.lock().unwrap();
            let vault = &state.vault;
            vault.sessions
                .iter()
                .find(|f| eq(&f.access, &hash) && f.exp > now() && f.until > now())
                .map(|f| {
                    let gemini = vault.clients.get(&f.client).is_some_and(|c| {
                        !c.redirects.is_empty() && c.redirects.iter().all(|u| crate::setup::google_redirect(u))
                    });
                    (f.exp, f.used.len(), f.audit_id.clone(), f.scope.clone(), gemini)
                })
        });
    let Some((exp, generation, audit, scope, gemini)) = verified else {
        let scopes = s.scopes();
        let err = if token.is_some() {
            ", error=\"invalid_token\""
        } else {
            ""
        };
        let challenge = format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/pin/mcp\", scope=\"{scopes}\"{err}",
            s.origin
        );
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, challenge)],
        )
            .into_response();
    };
    let mut claims = Claims::for_pin(&s.owner, &s.device, exp, scope);
    let access = digest(token.unwrap());
    claims.capture_session = access.clone();
    claims.pin_audit_id=Some(audit.clone());
    let service = Arc::downgrade(&s);
    claims.capture_live = Some(Arc::new(move || {
        service.upgrade().is_some_and(|s| {
            s.allowed()
                && s.state
                    .lock()
                    .unwrap()
                    .vault
                    .sessions
                    .iter()
                    .any(|f| f.exp > now() && f.until > now() && eq(&f.access, &access))
        })
    }));
    req.headers_mut().remove(header::AUTHORIZATION);
    if gemini {
        req.extensions_mut().insert(super::images::GeminiClient);
    }
    let post = req.method() == axum::http::Method::POST;
    req.extensions_mut().insert(claims);
    #[cfg(feature = "dev-execution")]
    let response = batch_cancel::forward(&s.gateway, req, next).await;
    #[cfg(not(feature = "dev-execution"))]
    let response = next.run(req).await;
    if post && response.status().is_success() {
        eprintln!(
            "PIN OAuth MCP at={} audit={audit} generation={generation} status={}",
            now(),
            response.status().as_u16()
        );
    }
    response
}

#[derive(Deserialize)]
struct Registration {
    redirect_uris: Vec<String>,
    token_endpoint_auth_method: Option<String>,
}
async fn register(State(s): State<Arc<Service>>, Json(mut reg): Json<Registration>) -> Response {
    let method = reg
        .token_endpoint_auth_method
        .unwrap_or_else(|| "client_secret_basic".into());
    if !matches!(
        method.as_str(),
        "none" | "client_secret_basic" | "client_secret_post"
    ) {
        eprintln!("PIN OAuth DCR rejected reason=invalid_client_metadata");
        return fail("invalid_client_metadata");
    }
    // Gemini can propose its full six-URI bundle. Negotiate only the approved
    // production URI (RFC 7591 §3.2.1), both in the response and in the vault.
    // Never filter arbitrary mixed requests or accept an alias at authorization.
    if s.gateway.auth.is_some()
        && method == "client_secret_post"
        && reg.redirect_uris.len() == 6
        && crate::setup::local_pin::callbacks(DINER_GEMINI_CALLBACK).is_ok_and(|bundle| {
            bundle.len() == 6 && bundle.iter().all(|uri| reg.redirect_uris.contains(uri))
        })
    {
        reg.redirect_uris.retain(|uri| uri == DINER_GEMINI_CALLBACK);
    }
    if reg.redirect_uris.iter().any(|u| loopback(u).is_some())
        && (method != "none" || reg.redirect_uris.len() != 1)
    {
        return fail("invalid_redirect_uri");
    }
    if reg.redirect_uris.is_empty()
        || reg.redirect_uris.len() > 8
        || !reg.redirect_uris.iter().all(|u| s.accepts_redirect(u))
    {
        eprintln!(
            "PIN OAuth DCR rejected reason=invalid_redirect_uri count={} method={method}",
            reg.redirect_uris.len()
        );
        return fail("invalid_redirect_uri");
    }
    let mut r = s.state.lock().unwrap();
    if r.registrations.0.elapsed() >= Duration::from_secs(60) {
        r.registrations = (Instant::now(), 0);
    }
    if r.registrations.1 >= 12 {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    r.registrations.1 += 1;
    let id = random();
    let secret = Zeroizing::new(random());
    let mut result = json!({"client_id":id,"redirect_uris":reg.redirect_uris,"token_endpoint_auth_method":method,
        "grant_types":["authorization_code","refresh_token"],"response_types":["code"],"scope":s.scopes()});
    if method != "none" {
        result["client_secret"] = json!(secret.as_str());
        result["client_secret_expires_at"] = json!(0)
    }
    let mut v = r.vault.clone();
    v.clients
        .retain(|_, client| client.approved || client.registered.saturating_add(3600) > now());
    if v.clients.len() >= 128 {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    v.clients.insert(
        id,
        Client {
            registered: now(),
            approved: false,
            redirects: reg.redirect_uris,
            method,
            secret_hash: digest(&secret),
        },
    );
    if s.commit(&mut r, v).is_err() {
        return storage();
    }
    (StatusCode::CREATED, Json(result)).into_response()
}
fn resource_ok(s: &Service, f: &Fields) -> bool {
    f.get("resource").is_none_or(|v| v == &s.resource)
}
async fn authorize(State(s): State<Arc<Service>>, RawQuery(q): RawQuery) -> Response {
    let Some(a) = fields(&q.unwrap_or_default()) else {
        return fail("invalid_request");
    };
    let client = get_arg(&a, "client_id");
    let redirect = get_arg(&a, "redirect_uri");
    let challenge = get_arg(&a, "code_challenge");
    let state = get_arg(&a, "state");
    let scope = a
        .get("scope")
        .map(String::as_str)
        .unwrap_or_else(|| s.scopes());
    if !resource_ok(&s, &a)
        || !s.allowed()
        || !s.accepts_redirect(redirect)
        || get_arg(&a, "response_type") != "code"
        || get_arg(&a, "code_challenge_method") != "S256"
        || state.is_empty()
        || state.len() > 4096
        || challenge.len() != 43
        || URL_SAFE_NO_PAD.decode(challenge).is_err()
    {
        eprintln!(
            "PIN OAuth authorize rejected reason=invalid_request redirect_ok={} pkce={} response_type={} state_len={} challenge_len={}",
            s.accepts_redirect(redirect),
            get_arg(&a, "code_challenge_method"),
            get_arg(&a, "response_type"),
            state.len(),
            challenge.len()
        );
        return fail("invalid_request");
    }
    if !scope.split_ascii_whitespace().any(|x| x == "dev:execute")
        || !scope.split_ascii_whitespace().all(|x| {
            s.scopes()
                .split_ascii_whitespace()
                .any(|allowed| x == allowed)
        })
        || scope
            .split_ascii_whitespace()
            .any(|x| x.starts_with("files:"))
            && !["files:read", "files:write"]
                .iter()
                .all(|required| scope.split_ascii_whitespace().any(|x| x == *required))
    {
        return fail("invalid_scope");
    }
    let mut r = s.state.lock().unwrap();
    if !r
        .vault
        .clients
        .get(client)
        .is_some_and(|c| c.redirects.iter().any(|v| registered_redirect(v, redirect)))
    {
        return fail("invalid_client");
    }
    if r.pending.as_ref().is_some_and(|p| p.end > Instant::now()) {
        return fail("temporarily_unavailable");
    }
    let nonce = random();
    let tag = &nonce[..8];
    let client_label = client_label(redirect);
    let development = scope.split_ascii_whitespace().any(|x| x == "files:write");
    let batch_disclosed = development && execution_enabled(&s.path);
    let rights = preset_rights(development, batch_disclosed);
    let notice = if development {
        format!("<p><strong>Quyền phát triển của chủ thiết bị</strong></p><p>{rights}</p>")
    } else {
        format!("<p>{rights}</p>")
    };
    let page = format!(
        r#"<!doctype html><html lang="vi"><meta charset="utf-8"><title>AgentBridge</title>
    <h2>AgentBridge · {client_label}</h2><p>Cho phép xem và điều khiển desktop đã ghép nối trong tối đa 30 ngày.</p>{notice}
    <p>Chỉ tiếp tục khi mã yêu cầu <b>{tag}</b> trùng với mã trong cửa sổ AgentBridge trên máy chủ.</p>
    <form method="post" action="/pin/approve"><input type="hidden" name="nonce" value="{nonce}">
    <label>PIN <input name="pin" type="password" autocomplete="off" inputmode="numeric" pattern="[0-9]{{8}}" maxlength="8" required></label>
    <button>Cho phép</button></form></html>"#
    );
    r.pending = Some(Flow {
        batch_disclosed,
        client: client.into(),
        redirect: redirect.into(),
        challenge: challenge.into(),
        state: state.into(),
        scope: scope.into(),
        nonce,
        pin: Zeroizing::new(format!("{:08}", rand::random_range(0..100_000_000u32))),
        attempts: 0,
        end: Instant::now() + Duration::from_secs(120),
    });
    Html(page).into_response()
}
async fn approve(State(s): State<Arc<Service>>, headers: HeaderMap, body: String) -> Response {
    let origin = headers.get(header::ORIGIN).and_then(|x| x.to_str().ok());
    let same_origin_null = origin == Some("null")
        && headers.get("sec-fetch-site").and_then(|x| x.to_str().ok()) == Some("same-origin");
    if (origin != Some(s.origin.as_str()) && !same_origin_null) || !s.allowed() {
        return fail("access_denied");
    }
    let Some(a) = form(&headers, &body) else {
        return fail("invalid_request");
    };
    let mut r = s.state.lock().unwrap();
    let Some(p) = r.pending.as_mut() else {
        return fail("access_denied");
    };
    if p.end <= Instant::now() || !eq(&p.nonce, get_arg(&a, "nonce")) {
        return fail("access_denied");
    }
    if !s.consent_current(p) {
        r.pending = None;
        return fail("access_denied");
    }
    if !eq(&p.pin, get_arg(&a, "pin")) {
        p.attempts += 1;
        if p.attempts >= 5 {
            r.pending = None;
        }
        return fail("access_denied");
    }
    let mut p = r.pending.take().unwrap();
    p.pin = Zeroizing::new(String::new());
    p.end = Instant::now() + Duration::from_secs(60);
    let code = Zeroizing::new(random());
    let mut redirect = url::Url::parse(&p.redirect).expect("allowlisted redirect");
    redirect
        .query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &p.state)
        .append_pair("iss", &s.origin);
    r.codes.retain(|_, f| f.end > Instant::now());
    r.codes.insert(digest(&code), p);
    Redirect::to(redirect.as_str()).into_response()
}
fn authenticate(v: &Vault, h: &HeaderMap, f: &Fields) -> Option<String> {
    let (id, secret, method) = if let Some(header) = h.get(header::AUTHORIZATION) {
        if f.contains_key("client_secret") {
            return None;
        }
        let (kind, raw) = header.to_str().ok()?.split_once(' ')?;
        if !kind.eq_ignore_ascii_case("basic") {
            return None;
        }
        let basic = Zeroizing::new(String::from_utf8(STANDARD.decode(raw).ok()?).ok()?);
        let (id, secret) = basic.split_once(':')?;
        if f.get("client_id").is_some_and(|i| i != id) {
            return None;
        }
        (
            id.to_owned(),
            Zeroizing::new(secret.to_owned()),
            "client_secret_basic",
        )
    } else {
        (
            f.get("client_id")?.clone(),
            Zeroizing::new(get_arg(f, "client_secret").to_owned()),
            if f.contains_key("client_secret") {
                "client_secret_post"
            } else {
                "none"
            },
        )
    };
    let c = v.clients.get(&id)?;
    (c.method == method && (method == "none" || eq(&c.secret_hash, &digest(&secret)))).then_some(id)
}
fn invalid_client() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error":"invalid_client"})),
    )
        .into_response()
}
async fn exchange(State(s): State<Arc<Service>>, headers: HeaderMap, body: String) -> Response {
    let Some(f) = form(&headers, &body) else {
        return fail("invalid_request");
    };
    if !resource_ok(&s, &f) || !s.allowed() {
        return fail("invalid_target");
    }
    let mut r = s.state.lock().unwrap();
    let Some(client) = authenticate(&r.vault, &headers, &f) else {
        return invalid_client();
    };
    let ts = now();
    let mut v = r.vault.clone();
    v.sessions.retain(|t| t.until > ts);
    let family = match get_arg(&f, "grant_type") {
        "authorization_code" => {
            let hash = digest(get_arg(&f, "code"));
            let Some(p) = r.codes.get(&hash) else {
                return fail("invalid_grant");
            };
            let verifier = get_arg(&f, "code_verifier");
            if p.end <= Instant::now()
                || !s.consent_current(p)
                || client != p.client
                || p.redirect != get_arg(&f, "redirect_uri")
                || !(43..=128).contains(&verifier.len())
                || !verifier
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
                || !eq(&p.challenge, &digest(verifier))
            {
                return fail("invalid_grant");
            }
            if v.sessions.len() >= 64 {
                return fail("temporarily_unavailable");
            }
            let p = r.codes.remove(&hash).unwrap();
            v.clients.get_mut(&client).unwrap().approved = true;
            v.sessions.push(Family {
                audit_id: Uuid::new_v4().simple().to_string(),
                client,
                scope: p.scope,
                access: String::new(),
                refresh: String::new(),
                used: vec![],
                exp: 0,
                until: ts + MONTH,
            });
            v.sessions.last_mut().unwrap()
        }
        "refresh_token" => {
            let hash = digest(get_arg(&f, "refresh_token"));
            if let Some(i) = v
                .sessions
                .iter()
                .position(|t| t.client == client && t.used.contains(&hash))
            {
                v.sessions.remove(i);
                if s.commit(&mut r, v).is_err() {
                    return storage();
                }
                return fail("invalid_grant");
            }
            let Some(t) = v
                .sessions
                .iter_mut()
                .find(|t| t.client == client && eq(&t.refresh, &hash))
            else {
                return fail("invalid_grant");
            };
            if f.get("scope").is_some_and(|scope| {
                scope
                    .split_ascii_whitespace()
                    .any(|x| !t.scope.split_ascii_whitespace().any(|y| x == y))
                    || !scope.split_ascii_whitespace().any(|x| x == "dev:execute")
            }) {
                return fail("invalid_scope");
            }
            if t.used.len() >= 2048 {
                return fail("invalid_grant");
            }
            if let Some(scope) = f.get("scope") {
                t.scope = scope.clone();
            }
            t.used.push(t.refresh.clone());
            t
        }
        _ => return fail("unsupported_grant_type"),
    };
    let access = Zeroizing::new(random());
    let refresh = Zeroizing::new(random());
    family.exp = (ts + access_ttl()).min(family.until);
    family.access = digest(&access);
    family.refresh = digest(&refresh);
    let generation = family.used.len();
    let audit = family.audit_id.clone();
    let reply = json!({"access_token":access.as_str(),"refresh_token":refresh.as_str(),"token_type":"Bearer",
        "scope":family.scope,"expires_in":family.exp-ts,"refresh_token_expires_in":family.until-ts});
    if s.commit(&mut r, v).is_err() {
        return storage();
    }
    eprintln!("PIN OAuth token issued at={ts} audit={audit} generation={generation}");
    Json(reply).into_response()
}
async fn revoke(State(s): State<Arc<Service>>, headers: HeaderMap, body: String) -> Response {
    let Some(f) = form(&headers, &body) else {
        return fail("invalid_request");
    };
    let mut r = s.state.lock().unwrap();
    let Some(client) = authenticate(&r.vault, &headers, &f) else {
        return invalid_client();
    };
    let Some(token) = f.get("token") else {
        return fail("invalid_request");
    };
    let h = digest(token);
    let mut v = r.vault.clone();
    v.sessions.retain(|t| {
        t.client != client || (!eq(&t.access, &h) && !eq(&t.refresh, &h) && !t.used.contains(&h))
    });
    if v.sessions.len() != r.vault.sessions.len() && s.commit(&mut r, v).is_err() {
        return storage();
    }
    StatusCode::OK.into_response()
}

#[cfg(test)]
#[path = "pin_tests.rs"]
mod tests;
