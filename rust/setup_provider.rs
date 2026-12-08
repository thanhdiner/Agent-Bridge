use super::{FULL_SCOPES, auth0_issuer, origin};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde::{Deserialize, de::DeserializeOwned};
use std::time::Duration;
use url::Url;
use zeroize::Zeroizing;

fn client() -> Result<Client> {
    Ok(Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .https_only(true)
        .timeout(Duration::from_secs(8))
        .build()?)
}

async fn request_json<T: DeserializeOwned>(
    request: RequestBuilder,
    token: &str,
    provider: &str,
    scope: &str,
    expected: StatusCode,
) -> Result<T> {
    let token = token.trim();
    ensure!(
        (12..=8192).contains(&token.len()) && token.bytes().all(|byte| byte.is_ascii_graphic()),
        "Dán token {provider} vào ô kiểm tra API."
    );
    let response = request.bearer_auth(token).send().await.map_err(|_| {
        anyhow::anyhow!("Không kết nối được API {provider}. Kiểm tra HTTPS rồi thử lại.")
    })?;
    match response.status() {
        status if status == expected => {}
        StatusCode::CONFLICT if expected == StatusCode::CREATED => {
            bail!(
                "Tài nguyên hoặc quyền đã tồn tại. Đối chiếu API, ứng dụng và Application Access trong Auth0 Dashboard."
            )
        }
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            bail!(
                "{provider} từ chối token. Kiểm tra tenant/tài khoản, hạn token và quyền {scope}."
            )
        }
        status => bail!(
            "API {provider} trả HTTP {}. Thử lại hoặc dùng Dashboard.",
            status.as_u16()
        ),
    }
    decode_response(response, provider).await
}

async fn decode_response<T: DeserializeOwned>(
    mut response: reqwest::Response,
    provider: &str,
) -> Result<T> {
    let mut body = Zeroizing::new(Vec::new());
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("Không đọc được phản hồi {provider}."))?
    {
        ensure!(
            body.len() + chunk.len() <= 256 * 1024,
            "Phản hồi {provider} quá lớn."
        );
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body)
        .map_err(|_| anyhow::anyhow!("Phản hồi {provider} không đúng định dạng."))
}

pub async fn ngrok_domain(input: &str, token: Zeroizing<String>) -> Result<Url> {
    #[derive(Deserialize)]
    struct Domain {
        domain: String,
    }
    #[derive(Deserialize)]
    struct Domains {
        reserved_domains: Vec<Domain>,
        next_page_uri: Option<String>,
    }
    let selected = if input.trim().is_empty() {
        None
    } else {
        Some(origin(input)?)
    };
    let mut url = Url::parse("https://api.ngrok.com/reserved_domains")?;
    url.query_pairs_mut().append_pair("limit", "2");
    if let Some(host) = selected.as_ref().and_then(Url::host_str) {
        url.query_pairs_mut().append_pair(
            "filter",
            &format!("domain == {}", serde_json::to_string(host)?),
        );
    }
    let request = client()?.get(url).header("ngrok-version", "2");
    let domains: Domains =
        request_json(request, &token, "ngrok", "domains:read", StatusCode::OK).await?;
    let [domain] = domains.reserved_domains.as_slice() else {
        bail!(
            "Không tìm được đúng một domain. Chọn domain trong ngrok Dashboard, dán URL HTTPS rồi kiểm tra lại."
        );
    };
    ensure!(
        domains.next_page_uri.is_none(),
        "Có nhiều domain. Dán URL HTTPS cụ thể rồi kiểm tra lại."
    );
    ensure!(
        !domain.domain.contains(['/', '\\', ':', '@', '?', '#', '*']),
        "ngrok không trả về hostname cụ thể."
    );
    let found = origin(&format!("https://{}", domain.domain))?;
    ensure!(
        selected.is_none_or(|selected| selected == found),
        "Domain này không khớp với tài khoản ngrok."
    );
    Ok(found)
}

fn auth0_management_url(issuer: &str, resource: &str) -> Result<Url> {
    let issuer = auth0_issuer(issuer)?;
    ensure!(
        issuer.port().is_none()
            && issuer
                .host_str()
                .is_some_and(|host| host.ends_with(".auth0.com")),
        "API chỉ nhận issuer tenant *.auth0.com trên HTTPS chuẩn. Với custom domain, dùng Auth0 Dashboard."
    );
    Ok(issuer.join(&format!("api/v2/{resource}"))?)
}

#[derive(Deserialize)]
struct Auth0Api {
    #[serde(default)]
    id: String,
    identifier: String,
    signing_alg: String,
    scopes: Vec<Auth0Scope>,
    #[serde(default)]
    allow_offline_access: bool,
    #[serde(default)]
    token_lifetime: u64,
}

#[derive(Deserialize)]
struct Auth0Scope {
    value: String,
}

fn check_auth0(apis: &[Auth0Api], audience: &str) -> Result<bool> {
    let api = apis
        .iter()
        .find(|api| api.identifier == audience)
        .context("Auth0 chưa có API với Identifier đúng bằng URL /mcp.")?;
    ensure!(
        api.signing_alg == "RS256",
        "Chọn RS256 trong cài đặt Auth0 API."
    );
    for scope in FULL_SCOPES {
        ensure!(
            api.scopes.iter().any(|entry| entry.value == *scope),
            "Thêm quyền {scope} trong Auth0 API → Permissions."
        );
    }
    Ok(api.allow_offline_access)
}

pub async fn auth0_api(issuer: &str, endpoint: &str, token: Zeroizing<String>) -> Result<bool> {
    let audience = origin(endpoint)?.join("mcp")?;
    let api = get_auth0_api(
        &client()?,
        &auth0_management_url(issuer, "")?,
        &audience,
        &token,
    )
    .await?;
    Ok(api.allow_offline_access)
}

async fn get_auth0_api(
    http: &Client,
    management: &Url,
    audience: &Url,
    token: &str,
) -> Result<Auth0Api> {
    let mut url = management.join("resource-servers")?;
    url.query_pairs_mut()
        .append_pair("identifiers", audience.as_str())
        .append_pair("include_fields", "true")
        .append_pair(
            "fields",
            "id,identifier,signing_alg,scopes,allow_offline_access,token_lifetime",
        );
    let apis: Vec<Auth0Api> = request_json(
        http.get(url),
        token,
        "Auth0",
        "read:resource_servers",
        StatusCode::OK,
    )
    .await?;
    check_auth0(&apis, audience.as_str())?;
    apis.into_iter()
        .find(|api| api.identifier == audience.as_str())
        .context("Auth0 chưa có API với Identifier đúng bằng URL /mcp.")
}

pub const ACCESS_SECONDS: u64 = 86_400;
pub const REFRESH_SECONDS: u64 = 5_184_000;

#[derive(Deserialize)]
struct RenewalClient {
    client_id: String,
    app_type: String,
    callbacks: Vec<String>,
    oidc_conformant: bool,
    token_endpoint_auth_method: String,
    grant_types: Vec<String>,
    #[serde(default)]
    refresh_token: serde_json::Map<String, serde_json::Value>,
}

impl RenewalClient {
    fn check(&self, client_id: &str, callback: &Url) -> Result<()> {
        ensure!(
            self.client_id == client_id
                && self.app_type == "spa"
                && self.oidc_conformant
                && self.token_endpoint_auth_method == "none"
                && self
                    .callbacks
                    .iter()
                    .any(|value| value == callback.as_str())
                && self
                    .grant_types
                    .iter()
                    .any(|grant| grant == "authorization_code"),
            "Xác minh Client ID, callback, SPA, OIDC và Authorization Code trong Dashboard. Với loại client khác, dùng hướng dẫn thủ công."
        );
        Ok(())
    }

    fn preset(&self) -> serde_json::Value {
        let mut grants = self.grant_types.clone();
        if !grants.iter().any(|grant| grant == "refresh_token") {
            grants.push("refresh_token".into());
        }
        let mut refresh = serde_json::json!({
            "rotation_type": "rotating",
            "expiration_type": "expiring",
            "token_lifetime": REFRESH_SECONDS,
            "idle_token_lifetime": REFRESH_SECONDS,
            "infinite_token_lifetime": false,
            "infinite_idle_token_lifetime": false,
        });
        for field in ["leeway", "policies"] {
            if let Some(value) = self.refresh_token.get(field) {
                refresh[field] = value.clone();
            }
        }
        serde_json::json!({"grant_types": grants, "refresh_token": refresh})
    }
}

pub async fn apply_renewal_preset(
    issuer: &str,
    audience: &Url,
    client_id: &str,
    callback: &Url,
    token: Zeroizing<String>,
) -> Result<()> {
    let management = auth0_management_url(issuer, "")?;
    apply_preset(
        &client()?,
        &management,
        audience,
        client_id,
        callback,
        &token,
    )
    .await
}

async fn apply_preset(
    http: &Client,
    management: &Url,
    audience: &Url,
    client_id: &str,
    callback: &Url,
    token: &str,
) -> Result<()> {
    let api = get_auth0_api(http, management, audience, token).await?;
    let api_id = valid_client_id(&api.id).context("Không xác định được ID API Auth0.")?;
    let api_url = management.join(&format!("resource-servers/{api_id}"))?;
    let client_id = valid_client_id(client_id)?;
    let client_url = management.join(&format!("clients/{client_id}"))?;
    let mut read_client = client_url.clone();
    read_client.query_pairs_mut().append_pair("include_fields", "true").append_pair(
        "fields", "client_id,app_type,callbacks,oidc_conformant,token_endpoint_auth_method,grant_types,refresh_token",
    );
    let current: RenewalClient = request_json(
        http.get(read_client),
        token,
        "Auth0",
        "read:clients",
        StatusCode::OK,
    )
    .await?;
    current.check(client_id, callback)?;
    let patch = current.preset();
    if !api.allow_offline_access || api.token_lifetime != ACCESS_SECONDS {
        let updated: Auth0Api = request_json(
            http.patch(api_url).json(&serde_json::json!({
                "allow_offline_access": true,
                "token_lifetime": ACCESS_SECONDS,
            })),
            token,
            "Auth0",
            "update:resource_servers",
            StatusCode::CREATED,
        )
        .await?;
        ensure!(
            check_auth0(std::slice::from_ref(&updated), audience.as_str())?
                && updated.token_lifetime == ACCESS_SECONDS,
            "Auth0 chưa xác nhận Access Token 86400 giây và Allow Offline Access. Kiểm tra API Settings."
        );
    }
    if current
        .grant_types
        .iter()
        .any(|grant| grant == "refresh_token")
        && renewal_matches(&current, &patch)
    {
        return Ok(());
    }
    let finish = async {
        let updated: RenewalClient = request_json(
            http.patch(client_url).json(&patch),
            token,
            "Auth0",
            "update:clients",
            StatusCode::OK,
        )
        .await?;
        updated.check(client_id, callback)?;
        ensure!(
            updated
                .grant_types
                .iter()
                .any(|grant| grant == "refresh_token")
                && renewal_matches(&updated, &patch),
            "Auth0 chưa xác nhận Refresh Token grant, rotation và hai lifetime."
        );
        Ok(())
    };
    finish.await.map_err(|error: anyhow::Error| {
        anyhow::anyhow!(
            "Phần API đã được xác nhận. Phần client cần kiểm tra hoặc chạy lại: {error}"
        )
    })
}

fn renewal_matches(client: &RenewalClient, patch: &serde_json::Value) -> bool {
    patch["refresh_token"].as_object().is_some_and(|values| {
        values
            .iter()
            .all(|(key, value)| client.refresh_token.get(key) == Some(value))
    })
}

pub async fn create_auth0_api(
    issuer: &str,
    audience: &Url,
    token: Zeroizing<String>,
) -> Result<()> {
    let request = client()?
        .post(auth0_management_url(issuer, "resource-servers")?)
        .json(&serde_json::json!({
            "name": "AgentBridge MCP",
            "identifier": audience.as_str(),
            "signing_alg": "RS256",
            "allow_offline_access": false,
            "scopes": [
                {"value": "devices:pair", "description": "Pair a Windows device"},
                {"value": "files:read", "description": "Read files allowed by AgentBridge"},
                {"value": "files:write", "description": "Write files allowed by AgentBridge"},
                {"value": "dev:execute", "description": "Use development and Windows desktop tools"}
            ],
            "subject_type_authorization": {
                "user": {"policy": "require_client_grant"},
                "client": {"policy": "deny_all"}
            }
        }));
    let api: Auth0Api = request_json(
        request,
        &token,
        "Auth0",
        "create:resource_servers",
        StatusCode::CREATED,
    )
    .await?;
    check_auth0(&[api], audience.as_str())?;
    Ok(())
}

pub fn chatgpt_callback(input: &str) -> Result<Url> {
    let callback =
        Url::parse(input.trim()).context("Dán URL callback chính xác do ChatGPT hiển thị.")?;
    let path = callback.path();
    let callback_id = path.strip_prefix("/connector/oauth/").is_some_and(|id| {
        (1..=128).contains(&id.len())
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    });
    ensure!(
        callback.scheme() == "https"
            && callback.host_str() == Some("chatgpt.com")
            && callback.port().is_none()
            && callback.username().is_empty()
            && callback.password().is_none()
            && callback.query().is_none()
            && callback.fragment().is_none()
            && (path == "/connector_platform_oauth_redirect" || callback_id),
        "Dùng callback HTTPS của ChatGPT trong trang quản lý kết nối."
    );
    Ok(callback)
}

#[derive(Deserialize)]
struct CallbackMetadata {
    issuer: String,
    #[serde(default)]
    authorization_response_iss_parameter_supported: bool,
}

fn stable_callback(issuer: &Url, metadata: &CallbackMetadata) -> Result<Url> {
    ensure!(
        metadata.issuer == issuer.as_str()
            && metadata.authorization_response_iss_parameter_supported,
        "Issuer chưa công bố RFC 9207. Dán callback chính xác do ChatGPT hiển thị."
    );
    chatgpt_callback("https://chatgpt.com/connector_platform_oauth_redirect")
}

pub async fn discover_callback(issuer: &Url) -> Result<Url> {
    let http = client()?;
    let mut response = http
        .get(issuer.join(".well-known/oauth-authorization-server")?)
        .send()
        .await
        .context("Không đọc được OAuth discovery. Dán callback từ ChatGPT.")?;
    if response.status() == StatusCode::NOT_FOUND {
        response = http
            .get(issuer.join(".well-known/openid-configuration")?)
            .send()
            .await
            .context("Không đọc được OpenID discovery. Dán callback từ ChatGPT.")?;
    }
    ensure!(
        response.status() == StatusCode::OK,
        "OAuth discovery chưa sẵn sàng. Dán callback từ ChatGPT."
    );
    let metadata = decode_response(response, "OAuth discovery").await?;
    stable_callback(issuer, &metadata)
}

pub fn valid_client_id(input: &str) -> Result<&str> {
    let id = input.trim();
    ensure!(
        (1..=128).contains(&id.len())
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "Dán Client ID từ Auth0 → Applications → Settings."
    );
    Ok(id)
}

fn public_client_payload(callback: &Url) -> serde_json::Value {
    serde_json::json!({
        "name":"AgentBridge ChatGPT",
        "app_type":"spa",
        "oidc_conformant":true,
        "token_endpoint_auth_method":"none",
        "grant_types":["authorization_code"],
        "callbacks":[callback.as_str()]
    })
}

pub async fn create_auth0_client(
    issuer: &str,
    callback: &Url,
    token: Zeroizing<String>,
) -> Result<String> {
    #[derive(Deserialize)]
    struct CreatedClient {
        client_id: String,
    }
    let request = client()?
        .post(auth0_management_url(issuer, "clients")?)
        .json(&public_client_payload(callback));
    let created: CreatedClient = request_json(
        request,
        &token,
        "Auth0",
        "create:clients",
        StatusCode::CREATED,
    )
    .await?;
    Ok(valid_client_id(&created.client_id)?.to_owned())
}

fn user_grant_payload(audience: &Url, client_id: &str) -> serde_json::Value {
    serde_json::json!({
        "client_id":client_id,
        "audience":audience.as_str(),
        "subject_type":"user",
        "scope":FULL_SCOPES,
        "organization_usage":"deny",
        "allow_all_scopes":false
    })
}

pub async fn grant_auth0_client(
    issuer: &str,
    audience: &Url,
    client_id: &str,
    token: Zeroizing<String>,
) -> Result<()> {
    #[derive(Deserialize)]
    struct CreatedGrant {
        client_id: String,
        audience: String,
        subject_type: String,
        scope: Vec<String>,
    }
    let request = client()?
        .post(auth0_management_url(issuer, "client-grants")?)
        .json(&user_grant_payload(audience, client_id));
    let grant: CreatedGrant = request_json(
        request,
        &token,
        "Auth0",
        "create:client_grants",
        StatusCode::CREATED,
    )
    .await?;
    ensure!(
        grant.client_id == client_id
            && grant.audience == audience.as_str()
            && grant.subject_type == "user"
            && grant.scope.len() == FULL_SCOPES.len()
            && FULL_SCOPES
                .iter()
                .all(|scope| grant.scope.iter().any(|value| value == *scope)),
        "Auth0 trả grant khác cấu hình yêu cầu. Đối chiếu Application Access trong Dashboard."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn management_preset_retries_only_the_unfinished_update() -> Result<()> {
        use axum::{
            Json, Router,
            extract::State,
            routing::{get, patch},
        };
        use serde_json::{Value, json};
        use std::sync::{Arc, Mutex};

        struct Settings {
            api: Value,
            client: Value,
            writes: Vec<&'static str>,
        }
        type Fixture = Arc<Mutex<Settings>>;
        let audience = Url::parse("https://gateway.example.test/mcp")?;
        let callback = chatgpt_callback("https://chatgpt.com/connector/oauth/fixture")?;
        let settings = Arc::new(Mutex::new(Settings {
            api: json!({
                "id": "api-id", "identifier": audience.as_str(), "signing_alg": "RS256",
                "scopes": FULL_SCOPES.iter().map(|scope| json!({"value":scope})).collect::<Vec<_>>(),
                "allow_offline_access": false, "token_lifetime": 3600,
            }),
            client: json!({
                "client_id": "app-id", "app_type": "spa", "oidc_conformant": true,
                "token_endpoint_auth_method": "none", "callbacks": [callback.as_str()],
                "grant_types": ["authorization_code"], "refresh_token": {"leeway": 2},
            }),
            writes: Vec::new(),
        }));
        let app = Router::new()
            .route(
                "/api/v2/resource-servers",
                get(|State(state): State<Fixture>| async move {
                    Json(json!([state.lock().unwrap().api.clone()]))
                }),
            )
            .route(
                "/api/v2/resource-servers/api-id",
                patch(
                    |State(state): State<Fixture>, Json(body): Json<Value>| async move {
                        assert_eq!(
                            body,
                            json!({"allow_offline_access": true, "token_lifetime": 86400})
                        );
                        let mut settings = state.lock().unwrap();
                        settings.writes.push("api");
                        settings.api["allow_offline_access"] = body["allow_offline_access"].clone();
                        settings.api["token_lifetime"] = body["token_lifetime"].clone();
                        (StatusCode::CREATED, Json(settings.api.clone()))
                    },
                ),
            )
            .route(
                "/api/v2/clients/app-id",
                get(|State(state): State<Fixture>| async move {
                    Json(state.lock().unwrap().client.clone())
                })
                .patch(
                    |State(state): State<Fixture>, Json(body): Json<Value>| async move {
                        let mut settings = state.lock().unwrap();
                        settings.writes.push("client");
                        if settings.writes.len() == 2 {
                            return (
                                StatusCode::FORBIDDEN,
                                Json(json!({"example":"omitted from app errors"})),
                            );
                        }
                        assert_eq!(body["refresh_token"]["leeway"], 2);
                        settings.client["grant_types"] = body["grant_types"].clone();
                        settings.client["refresh_token"] = body["refresh_token"].clone();
                        (StatusCode::OK, Json(settings.client.clone()))
                    },
                ),
            )
            .with_state(settings.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}/api/v2/", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let http = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()?;
        let token = "fixture-token-only";
        let wrong_callback = chatgpt_callback("https://chatgpt.com/connector/oauth/other")?;
        assert!(
            apply_preset(&http, &base, &audience, "app-id", &wrong_callback, token)
                .await
                .is_err()
        );
        assert!(settings.lock().unwrap().writes.is_empty());
        let denied = apply_preset(&http, &base, &audience, "app-id", &callback, token)
            .await
            .unwrap_err()
            .to_string();
        assert!(denied.contains("update:clients"));
        assert!(!denied.contains("omitted from app errors"));
        assert!(!denied.contains(token));
        apply_preset(&http, &base, &audience, "app-id", &callback, token).await?;
        apply_preset(&http, &base, &audience, "app-id", &callback, token).await?;
        assert_eq!(settings.lock().unwrap().writes, ["api", "client", "client"]);
        server.abort();
        Ok(())
    }

    #[test]
    fn renewal_preset_checks_client_and_preserves_existing_options() -> Result<()> {
        let callback = chatgpt_callback("https://chatgpt.com/connector/oauth/example_Id")?;
        let mut client: RenewalClient = serde_json::from_value(serde_json::json!({
            "client_id": "fixture-id", "app_type": "spa", "oidc_conformant": true,
            "token_endpoint_auth_method": "none",
            "callbacks": [callback.as_str()],
            "grant_types": ["authorization_code", "implicit"],
            "refresh_token": {"leeway": 4, "policies": []},
        }))?;
        assert!(client.check("other-id", &callback).is_err());
        assert!(
            client
                .check(
                    "fixture-id",
                    &chatgpt_callback("https://chatgpt.com/connector/oauth/other_callback",)?
                )
                .is_err()
        );
        client.check("fixture-id", &callback)?;
        let patch = client.preset();
        assert_eq!(
            patch,
            serde_json::json!({
                "grant_types": ["authorization_code", "implicit", "refresh_token"],
                "refresh_token": {
                    "rotation_type": "rotating", "expiration_type": "expiring",
                    "token_lifetime": 5184000, "idle_token_lifetime": 5184000,
                    "infinite_token_lifetime": false, "infinite_idle_token_lifetime": false,
                    "leeway": 4, "policies": [],
                },
            })
        );
        assert!(!renewal_matches(&client, &patch));
        client.refresh_token = patch["refresh_token"].as_object().unwrap().clone();
        assert!(renewal_matches(&client, &patch));
        client.refresh_token.remove("idle_token_lifetime");
        assert!(!renewal_matches(&client, &patch));
        assert_eq!(ACCESS_SECONDS, 86400);
        Ok(())
    }

    #[test]
    fn client_and_grant_have_only_the_approved_callback_and_scopes() -> Result<()> {
        let callback = chatgpt_callback("https://chatgpt.com/connector/oauth/example_Id")?;
        let payload = public_client_payload(&callback);
        assert_eq!(payload["callbacks"], serde_json::json!([callback.as_str()]));
        assert_eq!(payload["token_endpoint_auth_method"], "none");
        assert_eq!(
            payload["grant_types"],
            serde_json::json!(["authorization_code"])
        );
        assert!(payload.get("client_secret").is_none());
        let audience = Url::parse("https://assigned.ngrok-free.dev/mcp")?;
        let grant = user_grant_payload(&audience, "client_id");
        assert_eq!(grant["audience"], audience.as_str());
        assert_eq!(grant["scope"], serde_json::json!(FULL_SCOPES));
        assert_eq!(grant["subject_type"], "user");
        assert_eq!(grant["allow_all_scopes"], false);
        for callback in [
            "http://chatgpt.com/connector_platform_oauth_redirect",
            "https://other.test/connector/oauth/test",
            "https://user@chatgpt.com/connector/oauth/test",
            "https://chatgpt.com/connector/oauth/test?code=private",
            "https://chatgpt.com/connector/oauth/test/other",
        ] {
            assert!(chatgpt_callback(callback).is_err(), "{callback}");
        }
        Ok(())
    }

    #[test]
    fn stable_callback_requires_exact_issuer_and_rfc_9207_advertisement() -> Result<()> {
        let issuer = auth0_issuer("example.us.auth0.com")?;
        let mut metadata: CallbackMetadata =
            serde_json::from_value(serde_json::json!({"issuer":issuer.as_str()}))?;
        assert!(stable_callback(&issuer, &metadata).is_err());
        metadata.authorization_response_iss_parameter_supported = true;
        assert_eq!(
            stable_callback(&issuer, &metadata)?.path(),
            "/connector_platform_oauth_redirect"
        );
        metadata.issuer = "https://other.us.auth0.com/".into();
        assert!(stable_callback(&issuer, &metadata).is_err());
        Ok(())
    }

    #[test]
    fn auth0_checks_exact_audience_algorithm_and_requested_scopes() -> Result<()> {
        let audience = "https://bridge.test/mcp";
        let mut apis: Vec<Auth0Api> = serde_json::from_value(serde_json::json!([{
            "identifier": audience, "signing_alg":"RS256", "scopes":[
                {"value":"devices:pair"}, {"value":"files:read"}
            ], "allow_offline_access":true
        }]))?;
        assert!(check_auth0(&apis, audience).is_err());
        apis[0]
            .scopes
            .extend(["files:write", "dev:execute"].map(|value| Auth0Scope {
                value: value.into(),
            }));
        assert!(check_auth0(&apis, audience)?);
        assert!(check_auth0(&apis, "https://bridge.test/mcp/").is_err());
        apis[0].signing_alg = "HS256".to_owned();
        assert!(check_auth0(&apis, audience).is_err());
        Ok(())
    }

    #[test]
    fn auth0_management_tokens_are_only_sent_to_canonical_auth0_domains() {
        assert_eq!(
            auth0_management_url("https://test.us.auth0.com", "resource-servers")
                .unwrap()
                .as_str(),
            "https://test.us.auth0.com/api/v2/resource-servers"
        );
        for host in [
            "https://test.auth0.com.example.org",
            "https://test.auth0.com:444",
            "https://test.auth0.com@evil.test",
            "https://test.auth0.com/other",
        ] {
            assert!(auth0_management_url(host, "resource-servers").is_err());
        }
    }
}
