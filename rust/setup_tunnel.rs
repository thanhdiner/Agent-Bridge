use std::{net::TcpListener as PortReservation, path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use axum::{Router, http::StatusCode, routing::get};
use serde::Deserialize;
use tokio::{net::TcpListener, process::Command, time};
use url::Url;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

use super::origin;

#[derive(Deserialize)]
struct Endpoints {
    endpoints: Vec<Endpoint>,
}

#[derive(Deserialize)]
struct Endpoint {
    url: String,
    upstream: Upstream,
    inspect: bool,
}

#[derive(Deserialize)]
struct Upstream {
    url: String,
}

fn find_origin(
    endpoints: Endpoints,
    upstream: &Url,
    selected: Option<&Url>,
) -> Result<Option<Url>> {
    let mut found = None;
    for endpoint in endpoints.endpoints {
        if endpoint.inspect || Url::parse(&endpoint.upstream.url).as_ref().ok() != Some(upstream) {
            continue;
        }
        let Ok(url) = origin(&endpoint.url) else {
            continue;
        };
        let assigned_domain = url.port().is_none()
            && url.host_str().is_some_and(|host| {
                host.ends_with(".ngrok-free.dev") || host.ends_with(".ngrok-free.app")
            });
        if selected.map_or(assigned_domain, |selected| selected == &url) {
            ensure!(
                found.is_none(),
                "ngrok trả nhiều endpoint. Hãy chọn một URL HTTPS trong Dashboard → Domains."
            );
            found = Some(url);
        }
    }
    Ok(found)
}

async fn read_body(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(bytes.len() + chunk.len() <= max, "Phản hồi ngrok quá lớn.");
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn local_endpoints(http: &reqwest::Client, api: &str) -> Result<Endpoints> {
    let response = http.get(api).send().await?;
    ensure!(
        response.status() == StatusCode::OK,
        "Local ngrok API unavailable"
    );
    Ok(serde_json::from_slice(
        &read_body(response, 64 * 1024).await?,
    )?)
}

async fn health_matches(http: &reqwest::Client, base: &Url, route: &str, proof: &str) -> bool {
    let Ok(url) = base.join(route) else {
        return false;
    };
    let Ok(response) = http
        .get(url)
        .header("ngrok-skip-browser-warning", "1")
        .send()
        .await
    else {
        return false;
    };
    response.status() == StatusCode::OK
        && read_body(response, 512)
            .await
            .is_ok_and(|body| body == proof.as_bytes())
}

pub async fn discover(ngrok: &Path, token: &str, selected: Option<&Url>) -> Result<Url> {
    // Publish only a one-use health response during discovery. The real Gateway starts
    // separately after Auth0 is configured, with inspection and the local agent API disabled.
    let health = TcpListener::bind(("127.0.0.1", 0)).await?;
    let target = Url::parse(&format!("http://{}", health.local_addr()?))?;
    let route = format!("/healthz/{}", uuid::Uuid::new_v4().simple());
    let proof = uuid::Uuid::new_v4().simple().to_string();
    let response = proof.clone();
    let app = Router::new().route(&route, get(move || async move { response }));
    let mut server = tokio::task::JoinSet::new();
    server.spawn(async move { axum::serve(health, app).await });

    let api_port = PortReservation::bind(("127.0.0.1", 0))?;
    let api = api_port.local_addr()?;
    let config = tempfile::Builder::new()
        .prefix("agentbridge-ngrok-probe-")
        .tempdir()?;
    let file = config.path().join("ngrok.yml");
    std::fs::write(
        &file,
        format!(
            "version: 3\nagent:\n  web_addr: {api}\n  remote_management: false\n  update_check: false\n"
        ),
    )?;
    let mut command = Command::new(ngrok);
    command
        .args(["http", target.as_str(), "--inspect=false", "--config"])
        .arg(&file)
        .env("NGROK_AUTHTOKEN", token)
        .env_remove("NGROK_API_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .kill_on_drop(true);
    if let Some(url) = selected {
        command.arg("--url").arg(url.origin().ascii_serialization());
    }
    let local = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()?;
    let public = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()?;
    let endpoint_api = format!("http://{api}/api/endpoints");
    drop(api_port);
    let mut child = crate::external::managed_command(command)
        .spawn()
        .context("Không mở được ngrok.exe. Dùng bản Windows chính thức.")?;
    let mut saw_origin = false;
    let discovered = time::timeout(Duration::from_secs(30), async {
        loop {
            if child.try_wait()?.is_some() {
                bail!("ngrok đã dừng. Kiểm tra tài khoản đã xác minh, agent authtoken, domain đã chọn và giới hạn endpoint trong ngrok Dashboard.");
            }
            if let Ok(endpoints) = local_endpoints(&local, &endpoint_api).await
                && let Some(url) = find_origin(endpoints, &target, selected)?
            {
                saw_origin = true;
                if health_matches(&public, &url, &route, &proof).await {
                    return Ok(url);
                }
            }
            time::sleep(Duration::from_millis(450)).await;
        }
    }).await;
    let _ = child.start_kill();
    let _ = time::timeout(Duration::from_secs(3), child.wait()).await;
    discovered.unwrap_or_else(|_| {
        if saw_origin {
            bail!("Đã thấy URL ngrok nhưng kiểm tra HTTPS chưa tới máy này. Kiểm tra mạng hoặc endpoint đang dùng chung rồi thử lại.");
        }
        bail!("Chưa nhận được domain từ ngrok sau 30 giây. Kiểm tra mạng, authtoken và Dashboard → Domains. Có thể dán URL được cấp rồi thử lại.");
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn discovery_accepts_only_our_uninspected_https_endpoint() -> Result<()> {
        let target = Url::parse("http://127.0.0.1:34255/")?;
        let response =
            |candidates| serde_json::from_value::<Endpoints>(json!({"endpoints":candidates}));
        let endpoint = |url, upstream, inspect| json!({"url":url,"upstream":{"url":upstream},"inspect":inspect});
        assert!(find_origin(response(json!([]))?, &target, None)?.is_none());
        let selected = find_origin(
            response(json!([
                endpoint(
                    "https://foreign.ngrok-free.dev",
                    "http://127.0.0.1:4000",
                    false
                ),
                endpoint("https://inspect.ngrok-free.dev", target.as_str(), true),
                endpoint(
                    "https://sample.ngrok-free.dev.fake.test",
                    target.as_str(),
                    false
                ),
                endpoint(
                    "https://sample.ngrok-free.app",
                    "http://127.0.0.1:34255",
                    false
                )
            ]))?,
            &target,
            None,
        )?
        .unwrap();
        assert_eq!(selected.host_str(), Some("sample.ngrok-free.app"));
        assert!(
            find_origin(
                response(json!([
                    endpoint("https://one.ngrok-free.dev", target.as_str(), false),
                    endpoint("https://two.ngrok-free.dev", target.as_str(), false)
                ]))?,
                &target,
                None
            )
            .is_err()
        );
        let custom = origin("https://custom.test")?;
        assert_eq!(
            find_origin(
                response(json!([endpoint(
                    "https://custom.test",
                    target.as_str(),
                    false
                )]))?,
                &target,
                Some(&custom)
            )?,
            Some(custom)
        );
        Ok(())
    }

    #[tokio::test]
    async fn network_failure_and_wrong_health_proof_cannot_validate_an_origin() -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let local = Url::parse(&format!("http://{}", listener.local_addr()?))?;
        let mut server = tokio::task::JoinSet::new();
        server.spawn(async move {
            axum::serve(
                listener,
                Router::new().route("/healthz", get(|| async { "fixture" })),
            )
            .await
        });
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(1))
            .build()?;
        assert!(!health_matches(&http, &local, "healthz", "wrong").await);
        assert!(health_matches(&http, &local, "healthz", "fixture").await);
        server.shutdown().await;
        assert!(!health_matches(&http, &local, "healthz", "fixture").await);
        Ok(())
    }
}
