use super::*;
use crate::shared_auth::tests::Issuer;
use reqwest::{Client as Http, RequestBuilder};
const REDIRECT: &str = if cfg!(debug_assertions) {
    "https://chatgpt.com/connector/oauth/test"
} else {
    AGY_CALLBACK
};
#[tokio::test]
async fn diner_gemini_exact_only() -> Result<()> {
    let lab = Lab::new().await?;
    let uri = "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-d880d02919aca58996134e03";
    assert_eq!(client_label(uri), "Gemini");
    let endpoint = format!("{}/pin/register", lab.base);
    let mut bundle = crate::setup::local_pin::callbacks(uri)?;
    bundle.reverse();
    let response = lab.client.post(&endpoint)
        .json(&json!({"redirect_uris":bundle,"token_endpoint_auth_method":"client_secret_post"}))
        .send().await?;
    assert_eq!(response.status(), 201);
    let registration = response.json::<Value>().await?;
    assert_eq!(registration["redirect_uris"], json!([uri]));
    {
        let runtime = lab.service.state.lock().unwrap();
        let client = &runtime.vault.clients[registration["client_id"].as_str().unwrap()];
        assert_eq!(client.redirects, [uri]);
        assert!(!client.approved);
    }
    bundle[0] = "https://example.org/other".into();
    let response = lab.client.post(&endpoint)
        .json(&json!({"redirect_uris":bundle,"token_endpoint_auth_method":"client_secret_post"}))
        .send().await?;
    assert_eq!(response.status(), 400);
    for bad in [
        format!("{uri}/"),
        format!("{uri}?x=1"),
        format!("{uri}#fragment"),
        uri.replace("/r/", "/a/"),
        uri.replace("redirect.", "redirect-test."),
        uri.replace("redirect.", "redirect-sandbox."),
        uri.replace("https:", "http:"),
        uri.replace("e03", "e04"),
    ] {
        assert!(!callback(&bad));
        let response = lab.client.post(&endpoint)
            .json(&json!({"redirect_uris":[uri,bad],"token_endpoint_auth_method":"client_secret_post"}))
            .send().await?;
        assert_eq!(response.status(), 400);
        assert_eq!(response.json::<Value>().await?["error"], "invalid_redirect_uri");
    }
    let response = lab.client.post(&endpoint)
        .json(&json!({"redirect_uris":[uri],"token_endpoint_auth_method":"client_secret_post"}))
        .send().await?;
    assert_eq!(response.status(), 201);
    assert_eq!(response.json::<Value>().await?["redirect_uris"], json!([uri]));
    Ok(())
}
#[test]
fn callback_scope_matches_build() {
    assert!(callback(AGY_CALLBACK));
    assert!(callback(MUSE_CALLBACK));
    assert!(callback(GEMINI_CALLBACK));
    assert_eq!(client_label(AGY_CALLBACK), "Antigravity");
    assert_eq!(client_label(MUSE_CALLBACK), "Muse");
    assert_eq!(client_label(GEMINI_CALLBACK), "Gemini");
    assert_eq!(
        callback("https://chatgpt.com/connector/oauth/test"),
        cfg!(debug_assertions)
    );
    assert!(!callback(
        "https://antigravity.google/oauth-callback?other=1"
    ));
    assert!(!callback(
        "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-other"
    ));
    assert!(!callback(
        "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-0e2e16a0a43af2e1318b2dee/"
    ));
    assert!(!callback(
        "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-0e2e16a0a43af2e1318b2dee?x=1"
    ));
    assert!(!callback(
        "http://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-0e2e16a0a43af2e1318b2dee"
    ));
    assert!(!callback("https://agent.meta.ai/api/hatch/oauth/callback/"));
    assert!(!callback(
        "https://agent.meta.ai/api/hatch/oauth/callback?x=1"
    ));
    assert!(!callback("http://agent.meta.ai/api/hatch/oauth/callback"));
    assert!(!callback("https://agent.meta.ai/api/hatch/oauth/*"));
}
mod native_cli {
    include!("pin_cli_tests.rs");
}
struct Lab {
    _issuer: Option<Issuer>,
    redirect: &'static str,
    _dir: tempfile::TempDir,
    server: tokio::task::JoinHandle<()>,
    service: Arc<Service>,
    client: Http,
    base: String,
    id: String,
    verifier: String,
    public: url::Url,
}
impl Drop for Lab {
    fn drop(&mut self) {
        self.server.abort()
    }
}
impl Lab {
    async fn new() -> Result<Self> {
        Self::configured(false).await
    }
    async fn configured(images_enabled: bool) -> Result<Self> {
        Self::build(images_enabled, false).await
    }
    async fn build(images_enabled: bool, cli: bool) -> Result<Self> {
        let issuer = Issuer::start().await?;
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(&dir.path().join("devices.json"))?;
        let owner = Owner {
            issuer: issuer.url().into(),
            subject: "pin-test".into(),
        };
        let mut id = String::new();
        for name in ["other", "synthetic"] {
            let cred = crate::tools::sha256(name.as_bytes());
            let (code, d) = store.start(name, &cred).unwrap();
            let confirm = store.claim(&owner, &code, None).unwrap();
            assert!(store.confirm(&d, &code, &confirm, &cred)?);
            id = d;
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let public = if cli {
            url::Url::parse(&base)?
        } else {
            https_origin("https://agentbridge.test/")?
        };
        let resource = public.join("mcp")?.to_string();
        let gateway = Arc::new(Gateway {
            images: images_enabled
                .then(|| images::Cache::dedicated("https://images.test").unwrap()),
            issuer: issuer.url().into(),
            auth: Some(issuer.auth().await?),
            challenge: oauth_challenge(&public, &resource, false)?,
            resource,
            store: Mutex::new(store),
            agents: Agents::default(),
            setup_read_only: false,
            setup_access: dir.path().join(crate::setup::FULL_ACCESS_FILE),
        });
        assert!(Service::open(gateway.clone(), &public, &id).is_err());
        fs::write(dir.path().join(format!("{id}.desktop-only")), "")?;
        let service = Service::open(gateway.clone(), &public, &id)?;
        let router = app(gateway, &public).merge(service.routes(&public));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = Http::builder()
            .no_proxy()
            .timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let url = format!("{base}/pin/register");
        assert_eq!(
            client
                .post(&url)
                .json(&json!({"redirect_uris":["https://example.org"]}))
                .send()
                .await?
                .status(),
            400
        );
        let resp: Value = client
            .post(url)
            .json(&json!({"redirect_uris":[REDIRECT],"token_endpoint_auth_method":"none"}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(Self {
            _issuer: Some(issuer),
            redirect: REDIRECT,
            _dir: dir,
            server,
            service,
            client,
            base,
            id: resp["client_id"].as_str().unwrap().into(),
            verifier: random(),
            public,
        })
    }
    fn post(&self, path: &str, data: &[(&str, &str)]) -> RequestBuilder {
        self.client
            .post(format!("{}/pin/{path}", self.base))
            .header(header::ORIGIN, &self.service.origin)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(
                url::form_urlencoded::Serializer::new(String::new())
                    .extend_pairs(data.iter().copied())
                    .finish(),
            )
    }
    async fn request_pin(&self) -> Result<(String, String)> {
        let params = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("client_id", self.id.as_str()),
                ("response_type", "code"),
                ("redirect_uri", self.redirect),
                ("code_challenge_method", "S256"),
                ("code_challenge", &digest(&self.verifier)),
                ("state", "state-test"),
                ("scope", self.service.scopes()),
                ("resource", &self.service.resource),
            ])
            .finish();
        let reply = self
            .client
            .get(format!("{}/pin/authorize?{params}", self.base))
            .send()
            .await?
            .error_for_status()?;
        let page = reply.text().await?;
        let r = self.service.state.lock().unwrap();
        let p = r.pending.as_ref().unwrap();
        let dev = p.scope.contains("files:write");
        let batch = dev && cfg!(feature = "dev-execution")
            && self.service.path.with_file_name("execution.dev").is_file();
        let expected = if batch { 56 } else if dev { 55 } else { 30 };
        assert!(page.contains(&format!("{expected} công cụ")));
        assert_eq!(page.contains("PowerShell"), dev);
        assert_eq!(page.contains("execute"), batch);
        assert_eq!(page.contains("Duyệt lô nhạy cảm"), batch);
        assert!(page.contains(&preset_notice(dev, &self.service.path)));
        assert!(page.contains(&p.nonce) && !page.contains(p.pin.as_str()));
        assert_eq!(p.pin.len(), 8);
        assert!(p.end.duration_since(Instant::now()) <= Duration::from_secs(120));
        Ok((p.nonce.clone(), p.pin.to_string()))
    }
    async fn login(&self) -> Result<Value> {
        let (n, p) = self.request_pin().await?;
        let submit = || self.post("approve", &[("nonce", &n), ("pin", &p)]);
        let response = submit().send().await?;
        assert_eq!(response.status(), 303);
        assert_eq!(submit().send().await?.status(), 400);
        let location = url::Url::parse(response.headers()[header::LOCATION].to_str()?)?;
        let args = fields(location.query().unwrap()).unwrap();
        assert_eq!(args["state"], "state-test");
        assert_eq!(args["iss"], self.service.origin);
        let grant = |v: &str| {
            self.post(
                "token",
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", &self.id),
                    ("redirect_uri", self.redirect),
                    ("code", &args["code"]),
                    ("code_verifier", v),
                    ("resource", &self.service.resource),
                ],
            )
        };
        assert_eq!(grant(&random()).send().await?.status(), 400);
        let token: Value = grant(&self.verifier)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(grant(&self.verifier).send().await?.status(), 400);
        assert_eq!(token["expires_in"], 900);
        assert_eq!(token["refresh_token_expires_in"], 2592000);
        Ok(token)
    }
    fn rpc(&self, path: &str, a: &str, method: &str, params: Value) -> RequestBuilder {
        self.client
            .post(format!("{}{path}", self.base))
            .bearer_auth(a)
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
    }
    fn list(&self, a: &str) -> RequestBuilder {
        self.rpc("/pin/mcp", a, "tools/list", json!({}))
    }
    fn refresh(&self, rt: &str) -> RequestBuilder {
        self.post(
            "token",
            &[
                ("client_id", &self.id),
                ("grant_type", "refresh_token"),
                ("refresh_token", rt),
            ],
        )
    }
}

#[tokio::test]
async fn pin_notice_matches_catalog_with_and_without_marker() -> Result<()> {
    let lab = Lab::new().await?;
    let s = &lab.service;
    let batch = s.path.with_file_name("execution.dev");
    let dev = s.path.with_file_name(format!("{}.owner-dev", s.device));
    for (development, enabled) in [(false, true), (true, false), (true, true)] {
        if development {
            fs::write(&dev, &s.device)?;
        }
        if enabled {
            fs::write(&batch, "")?;
        } else {
            fs::remove_file(&batch)?;
        }
        let token = lab.login().await?;
        let list: Value = lab.list(token["access_token"].as_str().unwrap())
            .send().await?.error_for_status()?.json().await?;
        let tools = list["result"]["tools"].as_array().unwrap();
        let notice = preset_notice(development, &s.path);
        assert!(notice.starts_with(&format!("{} công cụ", tools.len())));
        assert_eq!(tools.iter().any(|t| t["name"] == "execute"), notice.contains("execute"));
    }
    Ok(())
}

#[cfg(feature = "dev-execution")]
#[tokio::test]
async fn stale_consent_cannot_cross_marker_changes() -> Result<()> {
    let lab = Lab::new().await?;
    let s = &lab.service;
    fs::write(s.path.with_file_name(format!("{}.owner-dev", s.device)), &s.device)?;
    let marker = s.path.with_file_name("execution.dev");
    let (nonce, pin) = lab.request_pin().await?;
    fs::write(&marker, "")?;
    let approve = lab.post("approve", &[("nonce", &nonce), ("pin", &pin)]).send().await?;
    assert_eq!(approve.status(), 400);
    assert!(s.state.lock().unwrap().pending.is_none());
    let (nonce, pin) = lab.request_pin().await?;
    let approved = lab.post("approve", &[("nonce", &nonce), ("pin", &pin)]).send().await?;
    assert_eq!(approved.status(), 303);
    let location = url::Url::parse(approved.headers()[header::LOCATION].to_str()?)?;
    let fields = fields(location.query().unwrap()).unwrap();
    fs::remove_file(&marker)?;
    let res = lab.post("token", &[
        ("grant_type", "authorization_code"),
        ("client_id", &lab.id),
        ("redirect_uri", lab.redirect),
        ("code", &fields["code"]),
        ("code_verifier", &lab.verifier),
        ("resource", &s.resource),
    ]).send().await?;
    assert_eq!(res.status(), 400);
    assert!(s.state.lock().unwrap().vault.sessions.is_empty());
    Ok(())
}

#[tokio::test]
async fn owner_dev_pin_requires_new_consent() -> Result<()> {
    let lab = Lab::new().await?;
    let old = lab.login().await?;
    let s = &lab.service;
    let marker = s.path.with_file_name(format!("{}.owner-dev", s.device));
    fs::write(&marker, &s.device)?;
    let rt = old["refresh_token"].as_str().unwrap();
    assert_eq!(
        lab.post(
            "token",
            &[
                ("client_id", &lab.id),
                ("grant_type", "refresh_token"),
                ("refresh_token", rt),
                ("scope", s.scopes())
            ]
        )
        .send()
        .await?
        .status(),
        400
    );
    let rotated: Value = lab
        .refresh(rt)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let old_access = rotated["access_token"].as_str().unwrap();
    let list: Value = lab.list(old_access).send().await?.json().await?;
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 30);
    let denied: Value = lab
        .rpc(
            "/pin/mcp",
            old_access,
            "tools/call",
            json!({"name":"powershell_status","arguments":{}}),
        )
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(denied["result"]["structuredContent"]["code"], "FORBIDDEN");
    let approved = lab.login().await?;
    let fresh: Value = lab
        .refresh(approved["refresh_token"].as_str().unwrap())
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(fresh["scope"], s.scopes());
    let a = fresh["access_token"].as_str().unwrap();
    let list: Value = lab.list(a).send().await?.json().await?;
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 55);
    #[cfg(feature = "dev-execution")]
    {
        fs::write(s.path.with_file_name("execution.dev"), "")?;
        let expanded: Value = lab.list(a).send().await?.json().await?;
        let catalog = expanded["result"]["tools"].as_array().unwrap();
        assert_eq!(catalog.len(), 56);
        assert_eq!(&catalog[..55], tools.as_slice());
        assert_eq!(catalog[55]["name"], "execute");
        assert_eq!(catalog[55]["inputSchema"]["required"], json!(["steps"]));
        assert_eq!(catalog[55]["annotations"]["destructiveHint"], true);
        let old: Value = lab.list(old_access).send().await?.json().await?;
        assert_eq!(old["result"]["tools"].as_array().unwrap().len(), 30);
    }
    for name in OWNER_DEV {
        assert!(tools.iter().any(|t| t["name"] == *name));
    }
    let denied: Value = lab
        .rpc(
            "/pin/mcp",
            a,
            "tools/call",
            json!({"name":"fs_stat","arguments":{"deviceId":"other","path":"C:/test"}}),
        )
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(denied["result"]["structuredContent"]["code"], "FORBIDDEN");
    fs::remove_file(marker)?;
    let list: Value = lab.list(a).send().await?.json().await?;
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 30);
    Ok(())
}

#[tokio::test]
async fn refresh_restart_replay_and_catalog() -> Result<()> {
    let lab = Lab::new().await?;
    let s = &lab.service;
    let metadata: Value = lab
        .client
        .get(format!(
            "{}/.well-known/oauth-protected-resource/pin/mcp",
            lab.base
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(metadata["resource"], s.resource);
    let old: Value = lab
        .client
        .get(format!(
            "{}/.well-known/oauth-protected-resource/mcp",
            lab.base
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        old["authorization_servers"][0],
        lab._issuer.as_ref().unwrap().url()
    );
    let token = lab.login().await?;
    let a = token["access_token"].as_str().unwrap();
    let rt = token["refresh_token"].as_str().unwrap();
    let encrypted = fs::read(&s.path)?;
    assert!(!encrypted.windows(rt.len()).any(|w| w == rt.as_bytes()));
    let plain = crate::shared_profile::dpapi(encrypted, false)?;
    assert!(
        !plain
            .windows(rt.len())
            .any(|w| w == rt.as_bytes() || w == a.as_bytes())
    );
    let reopened = Service::open(s.gateway.clone(), &lab.public, &s.device)?;
    assert!(
        reopened
            .state
            .lock()
            .unwrap()
            .vault
            .sessions
            .iter()
            .any(|t| t.refresh == digest(rt))
    );
    assert_eq!(
        lab.rpc("/mcp", a, "tools/list", json!({}))
            .send()
            .await?
            .status(),
        401
    );
    let list: Value = lab.list(a).send().await?.error_for_status()?.json().await?;
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 30);
    assert_eq!(
        tools
            .iter()
            .filter(|t| t["inputSchema"]["properties"]["autoScreenshot"]["enum"].is_array())
            .count(),
        11
    );
    let call = |name: &str, args: Value| {
        lab.rpc(
            "/pin/mcp",
            a,
            "tools/call",
            json!({"name":name,"arguments":args}),
        )
    };
    for (name, args) in [
        ("device_pair", json!({})),
        ("window_list", json!({"deviceId":"other"})),
        ("fs_list", json!({})),
    ] {
        let reply: Value = call(name, args).send().await?.json().await?;
        assert_eq!(reply["result"]["structuredContent"]["code"], "FORBIDDEN");
    }
    let devices: Value = call("device_list", json!({})).send().await?.json().await?;
    let found: Vec<Value> =
        serde_json::from_str(devices["result"]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["deviceId"], s.device);
    let until = {
        let mut r = s.state.lock().unwrap();
        r.vault.sessions[0].exp = now() - 1;
        r.vault.sessions[0].until
    };
    let denied = lab.list(a).send().await?;
    assert_eq!(denied.status(), 401);
    assert!(
        denied.headers()[header::WWW_AUTHENTICATE]
            .to_str()?
            .contains("invalid_token")
    );
    let rotated: Value = lab
        .refresh(rt)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(rotated["refresh_token"] != token["refresh_token"]);
    assert_eq!(s.state.lock().unwrap().vault.sessions[0].until, until);
    let fresh = rotated["access_token"].as_str().unwrap();
    assert_eq!(lab.list(fresh).send().await?.status(), 200);
    assert_eq!(lab.refresh(rt).send().await?.status(), 400);
    assert_eq!(lab.list(fresh).send().await?.status(), 401);
    assert!(
        Service::open(s.gateway.clone(), &lab.public, &s.device)?
            .state
            .lock()
            .unwrap()
            .vault
            .sessions
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn pin_expiry_lockout_and_revocation() -> Result<()> {
    let lab = Lab::new().await?;
    let s = &lab.service;
    let (n, p) = lab.request_pin().await?;
    s.state.lock().unwrap().pending.as_mut().unwrap().end = Instant::now();
    assert_eq!(
        lab.post("approve", &[("nonce", &n), ("pin", &p)])
            .send()
            .await?
            .status(),
        400
    );
    let (n, p) = lab.request_pin().await?;
    for _ in 0..5 {
        assert_eq!(
            lab.post("approve", &[("nonce", &n), ("pin", "wrong")])
                .send()
                .await?
                .status(),
            400
        );
    }
    assert_eq!(
        lab.post("approve", &[("nonce", &n), ("pin", &p)])
            .send()
            .await?
            .status(),
        400
    );
    let t = lab.login().await?;
    let a = t["access_token"].as_str().unwrap();
    let rt = t["refresh_token"].as_str().unwrap();
    for _ in 0..2 {
        assert_eq!(
            lab.post("revoke", &[("client_id", &lab.id), ("token", rt)])
                .send()
                .await?
                .status(),
            200
        );
    }
    assert_eq!(lab.list(a).send().await?.status(), 401);
    assert_eq!(lab.refresh(rt).send().await?.status(), 400);
    let t = lab.login().await?;
    s.state.lock().unwrap().vault.sessions[0].until = now() - 1;
    assert_eq!(
        lab.refresh(t["refresh_token"].as_str().unwrap())
            .send()
            .await?
            .status(),
        400
    );
    let t = lab.login().await?;
    let rt = t["refresh_token"].as_str().unwrap();
    let (a, b) = tokio::join!(lab.refresh(rt).send(), lab.refresh(rt).send());
    let mut statuses = [a?.status().as_u16(), b?.status().as_u16()];
    statuses.sort();
    assert_eq!(statuses, [200, 400]);
    assert!(s.state.lock().unwrap().vault.sessions.is_empty());
    let token = lab.login().await?;
    s.revoke_all()?;
    assert_eq!(
        lab.list(token["access_token"].as_str().unwrap())
            .send()
            .await?
            .status(),
        401
    );
    Ok(())
}

#[tokio::test]
#[ignore = "creates a native PIN window on the interactive desktop"]
async fn pin_windows_panel() -> Result<()> {
    let lab = Lab::new().await?;
    let _ = lab.request_pin().await?;
    panel::exercise(&lab.service)?;
    assert!(lab.service.state.lock().unwrap().pending.is_none());
    Ok(())
}

#[tokio::test]
async fn wrong_resource_client_and_removed_approval() -> Result<()> {
    let lab = Lab::new().await?;
    let t = lab.login().await?;
    let a = t["access_token"].as_str().unwrap();
    let rt = t["refresh_token"].as_str().unwrap();
    for extra in [
        ("resource", "https://wrong.invalid/mcp"),
        ("scope", "files:write"),
        ("client_id", "duplicate"),
    ] {
        let reply = lab
            .post(
                "token",
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", rt),
                    ("client_id", &lab.id),
                    extra,
                ],
            )
            .send()
            .await?;
        assert_eq!(reply.status(), 400);
    }
    let other: Value = lab
        .client
        .post(format!("{}/pin/register", lab.base))
        .json(
            &json!({"redirect_uris":[REDIRECT],"token_endpoint_auth_method":"client_secret_post"}),
        )
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let other_id = other["client_id"].as_str().unwrap();
    let secret = other["client_secret"].as_str().unwrap();
    let request = |key: &str| {
        lab.post(
            "token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", rt),
                ("client_id", other_id),
                ("client_secret", key),
            ],
        )
    };
    assert_eq!(request("wrong").send().await?.status(), 401);
    assert_eq!(request(secret).send().await?.status(), 400);
    assert_eq!(lab.list(a).send().await?.status(), 200);
    fs::remove_file(
        lab._dir
            .path()
            .join(format!("{}.desktop-only", lab.service.device)),
    )?;
    assert_eq!(lab.list(a).send().await?.status(), 401);
    assert_eq!(lab.refresh(rt).send().await?.status(), 400);
    Ok(())
}

#[tokio::test]
async fn dcr_accepts_exact_antigravity_callback_only() -> Result<()> {
    const AGY_CALLBACK: &str = "https://antigravity.google/oauth-callback";
    let lab = Lab::new().await?;
    let register = format!("{}/pin/register", lab.base);
    let ok = lab
        .client
        .post(&register)
        .json(&json!({"redirect_uris":[AGY_CALLBACK],"token_endpoint_auth_method":"none"}))
        .send()
        .await?;
    assert_eq!(ok.status(), 201);
    let body: Value = ok.json().await?;
    assert_eq!(body["redirect_uris"], json!([AGY_CALLBACK]));
    for bad in [
        "https://antigravity.google/oauth-callback/",
        "https://antigravity.google/oauth-callback?x=1",
        "https://antigravity.google/oauth-callback/extra",
        "https://antigravity.google/oauth/callback",
        "https://antigravity.google.com/oauth-callback",
        "http://antigravity.google/oauth-callback",
        "https://evil.example/oauth-callback",
    ] {
        let resp = lab
            .client
            .post(&register)
            .json(&json!({"redirect_uris":[bad],"token_endpoint_auth_method":"none"}))
            .send()
            .await?;
        assert_eq!(resp.status(), 400, "should reject {bad}");
        let err: Value = resp.json().await?;
        assert_eq!(err["error"], "invalid_redirect_uri", "should reject {bad}");
    }
    Ok(())
}

#[tokio::test]
async fn dcr_accepts_exact_gemini_callback_and_oauth_flow() -> Result<()> {
    let lab = Lab::configured(true).await?;
    let register = format!("{}/pin/register", lab.base);
    for bad in [
        "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-0e2e16a0a43af2e1318b2dee/",
        "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-0e2e16a0a43af2e1318b2dee?x=1",
        "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-0e2e16a0a43af2e1318b2dee/extra",
        "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-000000000000000000000000",
        "https://oauth-redirect.googleusercontent.com/r/*",
        "http://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-0e2e16a0a43af2e1318b2dee",
    ] {
        let resp = lab
            .client
            .post(&register)
            .json(&json!({"redirect_uris":[bad],"token_endpoint_auth_method":"none"}))
            .send()
            .await?;
        assert_eq!(resp.status(), 400, "should reject {bad}");
        let err: Value = resp.json().await?;
        assert_eq!(err["error"], "invalid_redirect_uri", "should reject {bad}");
    }
    let reg = lab
        .client
        .post(&register)
        .json(&json!({
            "redirect_uris": GEMINI_CALLBACKS,
            "token_endpoint_auth_method": "client_secret_basic",
            "client_name": "Gemini Web"
        }))
        .send()
        .await?;
    assert_eq!(reg.status(), 201);
    let reg_body: Value = reg.json().await?;
    assert_eq!(reg_body["redirect_uris"], json!(GEMINI_CALLBACKS));
    let client_id = reg_body["client_id"].as_str().unwrap();
    let client_secret = reg_body["client_secret"].as_str().unwrap();
    assert!(!client_secret.is_empty());

    let long_state = "g".repeat(1500);
    let verifier = random();
    let params = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("client_id", client_id),
            ("response_type", "code"),
            ("redirect_uri", GEMINI_CALLBACK),
            ("code_challenge_method", "S256"),
            ("code_challenge", &digest(&verifier)),
            ("state", long_state.as_str()),
            ("scope", lab.service.scopes()),
            ("resource", &lab.service.resource),
        ])
        .finish();
    let reply = lab
        .client
        .get(format!("{}/pin/authorize?{params}", lab.base))
        .send()
        .await?
        .error_for_status()?;
    let page = reply.text().await?;
    assert!(page.contains("Gemini"));
    let (nonce, pin) = {
        let r = lab.service.state.lock().unwrap();
        let p = r.pending.as_ref().unwrap();
        assert_eq!(client_label(&p.redirect), "Gemini");
        assert!(!page.contains(p.pin.as_str()));
        (p.nonce.clone(), p.pin.to_string())
    };
    let approve = || lab.post("approve", &[("nonce", &nonce), ("pin", &pin)]);
    let redir = approve().send().await?;
    assert_eq!(redir.status(), 303);
    assert_eq!(approve().send().await?.status(), 400);
    let location = url::Url::parse(redir.headers()[header::LOCATION].to_str()?)?;
    assert_eq!(
        format!(
            "{}{}",
            location.origin().ascii_serialization(),
            location.path()
        ),
        GEMINI_CALLBACK
    );
    let args = fields(location.query().unwrap()).unwrap();
    assert_eq!(args["state"], long_state);
    assert_eq!(args["iss"], lab.service.origin);

    let exchange = |secret: &str, v: &str| {
        lab.post(
            "token",
            &[
                ("grant_type", "authorization_code"),
                ("redirect_uri", GEMINI_CALLBACK),
                ("code", &args["code"]),
                ("code_verifier", v),
                ("resource", &lab.service.resource),
            ],
        )
        .basic_auth(client_id, Some(secret))
    };
    assert_eq!(
        exchange("wrong-secret", &verifier).send().await?.status(),
        401
    );
    assert_eq!(
        exchange(client_secret, &random()).send().await?.status(),
        400
    );
    let token: Value = exchange(client_secret, &verifier)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(
        exchange(client_secret, &verifier).send().await?.status(),
        400
    );
    let access = token["access_token"].as_str().unwrap();
    assert_eq!(lab.list(access).send().await?.status(), 200);
    assert_eq!(
        lab.rpc("/mcp", access, "tools/list", json!({}))
            .send()
            .await?
            .status(),
        401
    );
    let path =
        crate::shared::tests::gemini::pin_capture(&lab.base, &lab.service.device, access).await?;
    let get = || {
        lab.client
            .get(format!("{}{path}", lab.base))
            .header("host", "images.test")
            .send()
    };
    assert_eq!(
        lab.client
            .get(format!("{}{path}", lab.base))
            .send()
            .await
            .map_err(|e| e.without_url())?
            .status(),
        404
    );
    assert_eq!(get().await.map_err(|e| e.without_url())?.status(), 200);
    lab.post("revoke", &[("token", access)])
        .basic_auth(client_id, Some(client_secret))
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(get().await.map_err(|e| e.without_url())?.status(), 404);
    Ok(())
}

#[tokio::test]
async fn standalone_pin_clients_without_oidc() -> Result<()> {
    use crate::setup::local_pin;
    let google = "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-1234567890abcdef12345678";
    let gpt = "https://chatgpt.com/connector/oauth/test_app";
    for (redirect, dev) in [
        (AGY_CALLBACK, false),
        (MUSE_CALLBACK, true),
        (
            "https://chatgpt.com/connector_platform_oauth_redirect",
            true,
        ),
        (google, true),
        (gpt, true),
    ] {
        let dir = tempfile::tempdir()?;
        let host = local_pin::fixture(dir.path(), dev)?;
        let public = host.origin()?;
        let folder = dir.path().join("setup/pin-only");
        let resource = public.join("mcp")?.to_string();
        let gateway = Arc::new(Gateway {
            images: None,
            issuer: public.origin().ascii_serialization(),
            auth: None,
            challenge: oauth_challenge(&public, &resource, false)?,
            resource,
            store: Mutex::new(Store::open(&folder.join("devices.json"))?),
            agents: Agents::default(),
            setup_read_only: false,
            setup_access: folder.join(crate::setup::FULL_ACCESS_FILE),
        });
        let service = Service::open(gateway.clone(), &public, host.pin_device.as_ref().unwrap())?;
        let router = app(gateway, &public).merge(service.routes(&public));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = Http::builder()
            .no_proxy()
            .timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let lab = Lab {
            _issuer: None,
            _dir: dir,
            server,
            service,
            client,
            base,
            id: String::new(),
            verifier: random(),
            public,
            redirect,
        };
        for path in ["mcp", "api/pairing/start", "api/pairing/confirm"] {
            assert_eq!(
                lab.client
                    .post(format!("{}/{path}", lab.base))
                    .send()
                    .await?
                    .status(),
                404
            );
        }
        let metadata: Value = lab
            .client
            .get(format!(
                "{}/.well-known/oauth-authorization-server",
                lab.base
            ))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(
            metadata["code_challenge_methods_supported"],
            json!(["S256"])
        );
        let register = |uris: Vec<String>| {
            lab.client
                .post(format!("{}/pin/register", lab.base))
                .json(&json!({"redirect_uris":uris,"token_endpoint_auth_method":"none"}))
        };
        if redirect == MUSE_CALLBACK {
            for bad in [format!("{redirect}?extra=1"), format!("{redirect}/"), redirect.replace("meta.ai", "meta.ai.invalid")] {
                assert_eq!(register(vec![bad]).send().await?.status(), 400);
            }
        }
        let mut redirects = vec![redirect.to_owned()];
        if redirect == google || redirect == gpt {
            assert_eq!(register(redirects.clone()).send().await?.status(), 400);
            local_pin::approve_callback(&folder.join("redirects.json"), redirect)?;
            redirects = local_pin::callbacks(redirect)?;
            if redirect == google {
                assert_eq!(redirects.len(), 6);
            }
            assert_eq!(
                register(vec![format!("{redirect}x")])
                    .send()
                    .await?
                    .status(),
                400
            );
            assert_eq!(
                register(vec![GEMINI_CALLBACK.into()])
                    .send()
                    .await?
                    .status(),
                400
            );
        }
        let reg: Value = register(redirects)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let mut lab = lab;
        lab.id = reg["client_id"].as_str().unwrap().into();
        let tokens = lab.login().await?;
        let a = tokens["access_token"].as_str().unwrap();
        let list: Value = lab.list(a).send().await?.json().await?;
        assert_eq!(
            list["result"]["tools"].as_array().unwrap().len(),
            if dev { 55 + usize::from(cfg!(feature = "dev-execution")) } else { 30 }
        );
        let restarted = Service::open(
            lab.service.gateway.clone(),
            &lab.public,
            &lab.service.device,
        )?;
        assert_eq!(restarted.state.lock().unwrap().vault.sessions.len(), 1);
        let rotated: Value = lab
            .refresh(tokens["refresh_token"].as_str().unwrap())
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_ne!(rotated["refresh_token"], tokens["refresh_token"]);
        lab.service.revoke_all()?;
        assert_eq!(
            lab.list(rotated["access_token"].as_str().unwrap())
                .send()
                .await?
                .status(),
            401
        );
    }
    Ok(())
}
