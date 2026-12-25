use super::*;

#[tokio::test]
async fn native_redirect_pkce_pin_scope_and_rotation() -> Result<()> {
    let mut lab = Lab::new().await?;
    let uri = "http://127.0.0.1:12594/callback/utgNCP7f9nsi";
    let registered = "http://127.0.0.1:49153/callback/utgNCP7f9nsi";
    let endpoint = format!("{}/pin/register", lab.base);
    for bad in [
        "http://localhost:2222/callback/utgNCP7f9nsi",
        "http://127.0.0.2:2222/callback/utgNCP7f9nsi",
        "http://127.1:2222/callback/utgNCP7f9nsi",
        "http://127.0.0.1:02222/callback/utgNCP7f9nsi",
        "http://127.0.0.1:0/callback/utgNCP7f9nsi",
        "http://127.0.0.1:65536/callback/utgNCP7f9nsi",
        "http://127.0.0.1:2222@evil.test/callback/utgNCP7f9nsi",
        "http://127.0.0.1:2222/callback/*",
        "http://127.0.0.1:2222/callback/utgNCP7f9nsi#",
        "http://127.0.0.1:2222/callback/utgNCP7f9nsi?x",
        "http://127.0.0.1:2222/callback/%2fNCP7f9nsi",
        "http://[::ffff:127.0.0.1]:2222/callback/utgNCP7f9nsi",
    ] {
        assert!(loopback(bad).is_none());
        let res = lab
            .client
            .post(&endpoint)
            .json(&json!({"token_endpoint_auth_method":"none","redirect_uris":[bad]}))
            .send()
            .await?;
        assert_eq!(res.status(), 400, "{bad}");
    }
    assert!(loopback("http://[::1]:9999/callback/utgNCP7f9nsi").is_some());
    for req in [
        json!({"token_endpoint_auth_method":"none","redirect_uris":[uri,AGY_CALLBACK]}),
        json!({"redirect_uris":[uri]}),
    ] {
        assert_eq!(
            lab.client.post(&endpoint).json(&req).send().await?.status(),
            400
        );
    }
    let r = lab
        .client
        .post(&endpoint)
        .json(&json!({"token_endpoint_auth_method":"none","redirect_uris":[registered]}))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert!(r.get("client_secret").is_none());
    lab.id = r["client_id"].as_str().unwrap().into();
    lab.redirect = uri;
    for (redirect, method) in [
        (uri.replace("utgN", "aaaa"), "S256"),
        (uri.replace("127.0.0.1", "[::1]"), "S256"),
        (uri.to_string(), "plain"),
    ] {
        let params = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("client_id", lab.id.as_str()),
                ("redirect_uri", &redirect),
                ("response_type", "code"),
                ("state", "state"),
                ("code_challenge", &digest(&lab.verifier)),
                ("code_challenge_method", method),
            ])
            .finish();
        assert_eq!(
            lab.client
                .get(format!("{}/pin/authorize?{params}", lab.base))
                .send()
                .await?
                .status(),
            400
        );
    }
    let token = lab.login().await?;
    assert_eq!(token["scope"], SCOPES_PIN);
    let rt = token["refresh_token"].as_str().unwrap();
    let rotated = lab
        .refresh(rt)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_ne!(rotated["refresh_token"], rt);
    assert_eq!(rotated["scope"], SCOPES_PIN);
    assert_eq!(lab.refresh(rt).send().await?.status(), 400);
    Ok(())
}

#[tokio::test]
async fn agy_and_bare_codex_callbacks() -> Result<()> {
    for uri in [
        AGY_CALLBACK,
        MUSE_CALLBACK,
        GEMINI_CALLBACK,
        "http://127.0.0.1:10820/callback",
    ] {
        let mut lab = Lab::new().await?;
        let r = lab
            .client
            .post(format!("{}/pin/register", lab.base))
            .json(&json!({"token_endpoint_auth_method":"none","redirect_uris":[uri]}))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        lab.id = r["client_id"].as_str().unwrap().into();
        lab.redirect = uri;
        let s = &lab.service;
        fs::write(
            s.path.with_file_name(format!("{}.owner-dev", s.device)),
            &s.device,
        )?;
        fs::write(s.path.with_file_name("execution.dev"), "")?;
        let token = lab.login().await?;
        let list: Value = lab
            .list(token["access_token"].as_str().unwrap())
            .send()
            .await?
            .json()
            .await?;
        let tools = list["result"]["tools"].as_array().unwrap();
        for name in DESKTOP_ONLY.iter().chain(OWNER_DEV) {
            assert!(tools.iter().any(|t| t["name"] == *name), "{uri} {name}");
        }
        assert_eq!(
            tools.iter().any(|t| t["name"] == "execute"),
            cfg!(feature = "dev-execution")
        );
        assert!(!tools.iter().any(|t| t["name"] == "ui_wait"));
        lab.refresh(token["refresh_token"].as_str().unwrap())
            .send()
            .await?
            .error_for_status()?;
    }
    assert!(!registered_redirect(
        "http://127.0.0.1:10820/callback",
        "http://127.0.0.1:10820/callback/utgNCP7f9nsi"
    ));
    Ok(())
}

// Manual CLI harness. Only a new ephemeral test owner with no connected agent.
// A nonce supplied by the local test driver must match the pending test form.
#[tokio::test]
#[ignore = "external CLI test driver and synthetic PIN lab"]
async fn cli_login_lab() -> Result<()> {
    ensure!(cfg!(debug_assertions), "Debug only");
    let root = std::path::PathBuf::from(
        std::env::var_os("AGENTBRIDGE_TEST_CLI_DIR").context("Missing private test directory")?,
    );
    ensure!(
        root.is_dir() && !root.join("origin").exists(),
        "Fresh directory required"
    );
    let lab = Lab::build(false, true).await?;
    let s = &lab.service;
    fs::write(
        s.path.with_file_name(format!("{}.owner-dev", s.device)),
        &s.device,
    )?;
    fs::write(s.path.with_file_name("execution.dev"), "")?;
    fs::write(root.join("origin"), &lab.base)?;
    let deadline = Instant::now() + Duration::from_secs(360);
    while Instant::now() < deadline && !root.join("stop").exists() {
        if let Ok(n) = fs::read_to_string(root.join("approve")) {
            let pending = s
                .state
                .lock()
                .unwrap()
                .pending
                .as_ref()
                .map(|p| (p.nonce.clone(), p.pin.to_string(), p.redirect.clone()));
            if let Some((nonce, pin, uri)) = pending
                && n.trim() == nonce
                && (loopback(&uri).is_some() || uri == AGY_CALLBACK)
            {
                fs::remove_file(root.join("approve"))?;
                let r = lab
                    .post("approve", &[("nonce", &nonce), ("pin", &pin)])
                    .send()
                    .await?;
                assert_eq!(r.status(), 303);
                fs::write(
                    root.join("callback"),
                    r.headers()[header::LOCATION].to_str()?,
                )?;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}
