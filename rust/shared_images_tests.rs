use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

fn fixture(red: u8) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
    encoder.set_color(png::ColorType::Rgb);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&[red, 2, 3])?;
    writer.finish()?;
    Ok(bytes)
}

async fn capture(
    mcp: &Mcp,
    socket: &mut Socket,
    name: &str,
    args: Value,
    png: &[u8],
) -> Result<Value> {
    let encoded = STANDARD.encode(png);
    let (reply, sent) = tokio::join!(mcp.call(name, args), async {
        let cmd = next(socket).await?;
        send(
            socket,
            json!({"type":1,"target":"SubmitResult","arguments":[{
                "commandId":cmd["arguments"][0]["commandId"],"success":true,
                "data":{"width":1,"pngBase64":encoded}
            }]}),
        )
        .await
    });
    sent?;
    let reply = reply?;
    assert!(reply["structuredContent"] == json!({"width":1}));
    assert!(reply["content"][1] == json!({"type":"image","mimeType":"image/png","data":encoded}));
    Ok(serde_json::from_str(
        reply["content"][0]["text"].as_str().unwrap(),
    )?)
}

async fn fetch(g: &TestGateway, path: &str, expected: Option<&[u8]>) -> Result<()> {
    let started = Instant::now();
    let response = g
        .http
        .get(format!("{}{path}", g.base))
        .send()
        .await
        .map_err(|e| e.without_url())?;
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    if let Some(bytes) = expected {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
        assert!(
            response
                .bytes()
                .await
                .map_err(|e| e.without_url())?
                .as_ref()
                == bytes
        );
        println!("synthetic GET {:?}", started.elapsed());
    } else {
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(
            response
                .bytes()
                .await
                .map_err(|e| e.without_url())?
                .is_empty()
        );
    }
    Ok(())
}

#[tokio::test]
async fn google_only_and_revoke() -> Result<()> {
    let issuer = Issuer::start().await?;
    for enabled in [false, true] {
        let g = TestGateway::configured(&issuer, Arc::new(tempfile::tempdir()?), false, enabled)
            .await?;
        let mut client = Mcp::open(&g, issuer.token("owner", "original")?).await?;
        let secret = "a".repeat(64);
        let id = g.pair(&client, "fixture", &secret).await?;
        let mut socket = g.agent(&id, &secret, json!([])).await?;
        let mut images = vec![];
        for ua in ["ChatGPT", "Antigravity", "Googlebot", "Google"] {
            let mut headers = HeaderMap::new();
            headers.insert("x-forwarded-host", HeaderValue::from_static("invalid.test"));
            client.http = reqwest::Client::builder()
                .no_proxy()
                .default_headers(headers)
                .user_agent(ua)
                .timeout(Duration::from_secs(5))
                .build()?;
            for (i, (name, args)) in [
                ("screen_screenshot", json!({})),
                ("window_screenshot", json!({"windowHandle":"0x123"})),
                (
                    "window_focus",
                    json!({"windowHandle":"0x123","autoScreenshot":"window"}),
                ),
            ]
            .into_iter()
            .enumerate()
            {
                let png = fixture(i as u8)?;
                let started = Instant::now();
                let data = capture(&client, &mut socket, name, args, &png).await?;
                if !enabled || ua != "Google" {
                    assert!(data == json!({"width":1}));
                    continue;
                }
                println!("synthetic MCP {name} {:?}", started.elapsed());
                let url = url::Url::parse(data["imageUrl"].as_str().context("missing imageUrl")?)?;
                assert!(
                    url.as_str()
                        .starts_with("https://agentbridge.test/capture/")
                );
                let expiry = data["imageUrlExpiresAt"].as_u64().unwrap();
                let now = jsonwebtoken::get_current_timestamp();
                assert!(expiry > now && expiry <= now + 90);
                assert!(data["imageUrlInstruction"].is_string());
                images.push((url.path().to_owned(), png));
            }
        }
        if enabled {
            assert_eq!(images.len(), 3);
            for (path, bytes) in &images {
                fetch(&g, path, Some(bytes)).await?;
                fetch(&g, &format!("{path}?other=1"), None).await?;
            }
            fetch(&g, &format!("/capture/{}", "x".repeat(43)), None).await?;
            let mut member = Mcp::open(&g, issuer.token("guest", "original")?).await?;
            member.http = client.http.clone();
            let grant = grant_access(&client, &member, &id, "develop", "guest").await?;
            let png = fixture(99)?;
            let metadata = capture(
                &member,
                &mut socket,
                "screen_screenshot",
                json!({"deviceId":id}),
                &png,
            )
            .await?;
            let url = url::Url::parse(metadata["imageUrl"].as_str().context("missing guest URL")?)?;
            fetch(&g, url.path(), Some(&png)).await?;
            client
                .call(
                    "device_access_revoke",
                    json!({"deviceId":id,"grantId":grant}),
                )
                .await?;
            grant_access(&client, &member, &id, "develop", "guest").await?;
            fetch(&g, url.path(), None).await?;
            fetch(&g, &images[0].0, Some(&images[0].1)).await?;
            client
                .call("device_unpair", json!({"pairedDeviceId":id}))
                .await?;
            for (path, _) in images {
                fetch(&g, &path, None).await?;
            }
        }
    }
    Ok(())
}

pub(in crate::shared) async fn pin_capture(
    base: &str,
    device: &str,
    access: &str,
) -> Result<String> {
    let credential = crate::tools::sha256(b"synthetic");
    let mut socket = TestGateway::connect(base, device, &credential).await?;
    send(&mut socket, json!({"protocol":"json","version":1})).await?;
    assert_eq!(next(&mut socket).await?["agentBridgeExternalCatalog"], 1);
    let mcp = Mcp {
        http: reqwest::Client::builder()
            .no_proxy()
            .user_agent("Google")
            .timeout(Duration::from_secs(5))
            .build()?,
        url: format!("{base}/pin/mcp"),
        token: access.into(),
    };
    let data = capture(
        &mcp,
        &mut socket,
        "screen_screenshot",
        json!({}),
        &fixture(42)?,
    )
    .await?;
    let url = url::Url::parse(data["imageUrl"].as_str().context("missing PIN imageUrl")?)?;
    assert_eq!(url.origin().ascii_serialization(), "https://images.test");
    Ok(url.path().to_owned())
}
