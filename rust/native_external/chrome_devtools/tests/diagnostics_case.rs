use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    response::{Html, Redirect},
    routing::{get, post},
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::{Host, call_chrome, input_case::node_host};

pub(super) async fn run(host: &Host) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let router = Router::new()
        .route(
            "/console",
            get(|| async {
                Html(
                    r#"<!doctype html><script>
            console.log('old fixture');
            console.warn('repeat fixture', {n:9});
            console.warn('repeat fixture', {n:9});
            console.info('info fixture');
            throw new Error('uncaught fixture');
        </script>"#,
                )
            }),
        )
        .route(
            "/next",
            get(|| async {
                Html(
                    r#"<!doctype html><script>
            console.warn('new fixture');
        </script>"#,
                )
            }),
        )
        .route(
            "/api",
            post(|| async {
                (
                    [
                        ("x-fixture-response", "local"),
                        ("set-cookie", "fixtureReply=yes; Path=/"),
                    ],
                    "fixture response",
                )
            }),
        )
        .route("/redirect", get(|| async { Redirect::temporary("/final") }))
        .route("/final", get(|| async { "redirect destination" }))
        .route(
            "/binary",
            get(|| async {
                (
                    [("content-type", "application/octet-stream")],
                    [0_u8, 1, 255, 9],
                )
            }),
        );
    let task = tokio::spawn(async move { axum::serve(listener, router).await });
    let _server = Server(task);
    let native = exercise(host, &base, "rust").await?;
    if let Some(node) = node_host()? {
        let legacy = exercise(&node, &base, "node").await?;
        assert_eq!(
            native, legacy,
            "diagnostics API content differs across providers"
        );
        eprintln!("Console and network diagnostics matched Node on the isolated fixture");
    }
    Ok(())
}

async fn exercise(host: &Host, base: &str, label: &str) -> Result<Value> {
    let url = format!("{base}/console?run={label}");
    let opened = invoke(host, "new_page", json!({"url":url})).await?;
    let page = opened["pages"]
        .as_array()
        .context("page list")?
        .iter()
        .find(|page| page["url"] == url)
        .context("console fixture tab")?["id"]
        .clone();
    let listed = invoke(
        host,
        "list_console_messages",
        json!({
            "pageId":page, "types":["warn","info"], "pageSize":1, "includeStackTraces":true
        }),
    )
    .await?;
    let warning = &listed["consoleMessages"][0];
    assert_eq!(warning["type"], "warn");
    assert_eq!(warning["count"], 2);
    assert_eq!(warning["argsCount"], 2);
    assert_eq!(listed["pagination"]["totalPages"], 2);
    let message_id = &warning["id"];
    let detail = invoke(
        host,
        "get_console_message",
        json!({"pageId":page,"msgid":message_id}),
    )
    .await?;
    let detail = &detail["consoleMessage"];
    assert_eq!(detail["type"], "warn");
    assert_eq!(detail["text"], warning["text"]);
    assert_eq!(detail["args"], json!(["repeat fixture", "{\"n\":9}"]));

    let errors = invoke(
        host,
        "list_console_messages",
        json!({"pageId":page,"types":["error"]}),
    )
    .await?;
    let errors = errors["consoleMessages"]
        .as_array()
        .context("exception messages")?;
    assert!(errors.iter().any(|record| {
        record["text"]
            .as_str()
            .is_some_and(|text| text.contains("uncaught fixture"))
    }));

    let network = network_details(host, &page).await?;
    invoke(
        host,
        "navigate_page",
        json!({"pageId":page,"url":format!("{url}#anchor")}),
    )
    .await?;
    let same_document = invoke(
        host,
        "list_console_messages",
        json!({"pageId":page,"types":["warn"]}),
    )
    .await?;
    assert_eq!(same_document["consoleMessages"][0]["id"], *message_id);

    invoke(
        host,
        "navigate_page",
        json!({"pageId":page,"url":format!("{base}/next?run={label}")}),
    )
    .await?;
    let current = invoke(
        host,
        "list_console_messages",
        json!({"pageId":page,"types":["warn"]}),
    )
    .await?;
    assert_eq!(
        current["consoleMessages"]
            .as_array()
            .context("current messages")?
            .len(),
        1
    );
    assert_eq!(current["consoleMessages"][0]["text"], "new fixture");
    let retained = invoke(
        host,
        "list_console_messages",
        json!({
            "pageId":page,"types":["warn"],"includePreservedMessages":true
        }),
    )
    .await?;
    let retained = retained["consoleMessages"]
        .as_array()
        .context("preserved messages")?;
    assert_eq!(retained.len(), 2);
    assert_eq!(retained[0]["id"], *message_id);
    let live = call_chrome(
        host,
        "list_network_requests",
        json!({"pageId":page,"resourceTypes":["fetch"]}),
    )
    .await;
    assert_ne!(live.is_error, Some(true), "{:?}", live.content);
    assert!(
        live.structured_content
            .as_ref()
            .and_then(|data| data["networkRequests"].as_array())
            .is_none_or(Vec::is_empty)
    );
    let older = invoke(
        host,
        "list_network_requests",
        json!({
            "pageId":page,"resourceTypes":["fetch"],"includePreservedRequests":true
        }),
    )
    .await?;
    assert!(
        older["networkRequests"]
            .as_array()
            .context("preserved requests")?
            .iter()
            .any(|request| request["url"]
                .as_str()
                .is_some_and(|url| url.ends_with("/api")))
    );
    let missing = call_chrome(
        host,
        "get_console_message",
        json!({"pageId":page,"msgid":99999}),
    )
    .await;
    assert_eq!(missing.is_error, Some(true));
    invoke(host, "close_page", json!({"pageId":page})).await?;

    Ok(json!({
        "text": warning["text"], "args":detail["args"],
        "type":warning["type"], "count":warning["count"], "pagination":listed["pagination"], "network":network
    }))
}

async fn network_details(host: &Host, page: &Value) -> Result<Value> {
    let fetched = call_chrome(host, "evaluate_script", json!({
        "pageId":page, "waitForStableDom":false,
        "function":r#"async () => {
            document.cookie = 'fixtureRequest=yes; Path=/';
            const payload = await fetch('/api', {method:'POST', headers:{'X-Fixture-Request':'synthetic'}, body:'payload'});
            await payload.text();
            await (await fetch('/redirect')).text();
            await (await fetch('/binary')).arrayBuffer();
            return true;
        }"#
    })).await;
    ensure!(fetched.is_error != Some(true), "{:?}", fetched.content);
    let requests = invoke(
        host,
        "list_network_requests",
        json!({
            "pageId":page, "resourceTypes":["fetch"],"pageSize":1
        }),
    )
    .await?;
    assert!(
        requests["pagination"]["totalPages"]
            .as_u64()
            .is_some_and(|pages| pages >= 3)
    );
    let all = invoke(
        host,
        "list_network_requests",
        json!({"pageId":page, "resourceTypes":["fetch"]}),
    )
    .await?;
    let reqid = |suffix: &str| -> Result<Value> {
        Ok(all["networkRequests"]
            .as_array()
            .context("network list")?
            .iter()
            .find(|record| {
                record["url"]
                    .as_str()
                    .is_some_and(|url| url.ends_with(suffix))
            })
            .with_context(|| format!("fixture request {suffix}"))?["requestId"]
            .clone())
    };
    let post_id = reqid("/api")?;
    let post = invoke(
        host,
        "get_network_request",
        json!({"pageId":page, "reqid":post_id}),
    )
    .await?;
    let post = &post["networkRequest"];
    assert_eq!(post["method"], "POST");
    assert_eq!(post["status"], "200");
    assert_eq!(post["requestBody"], "payload");
    assert_eq!(post["responseBody"], "fixture response");
    assert_eq!(post["requestHeaders"]["x-fixture-request"], "synthetic");
    assert!(
        post["requestHeaders"]["cookie"]
            .as_str()
            .unwrap_or_default()
            .contains("fixtureRequest=yes"),
        "{post}"
    );
    assert_eq!(post["responseHeaders"]["x-fixture-response"], "local");
    assert!(
        post["responseHeaders"]["set-cookie"]
            .as_str()
            .unwrap_or_default()
            .contains("fixtureReply=yes"),
        "{post}"
    );
    let redirect = invoke(
        host,
        "get_network_request",
        json!({"pageId":page,"reqid":reqid("/final")?}),
    )
    .await?;
    let redirect = &redirect["networkRequest"];
    assert_eq!(redirect["responseBody"], "redirect destination");
    assert_eq!(redirect["redirectChain"][0]["status"], "307");
    assert!(
        redirect["redirectChain"][0]["url"]
            .as_str()
            .is_some_and(|url| url.ends_with("/redirect"))
    );

    let root = tempfile::tempdir()?;
    let requested = root.path().join("fixture.txt");
    let binary = invoke(
        host,
        "get_network_request",
        json!({
            "pageId":page, "reqid":reqid("/binary")?, "responseFilePath":requested
        }),
    )
    .await?;
    assert!(
        binary["networkRequest"]["responseBodyFilePath"]
            .as_str()
            .is_some()
    );
    assert_eq!(
        std::fs::read(requested.with_extension("network-response"))?,
        [0, 1, 255, 9]
    );
    let request = root.path().join("fixture-post.txt");
    let saved = invoke(
        host,
        "get_network_request",
        json!({
            "pageId":page,"reqid":post_id,"requestFilePath":request
        }),
    )
    .await?;
    assert!(
        saved["networkRequest"]["requestBodyFilePath"]
            .as_str()
            .is_some()
    );
    assert_eq!(
        std::fs::read(request.with_extension("network-request"))?,
        b"payload"
    );
    let outside = tempfile::NamedTempFile::new_in(std::env::current_dir()?)?;
    let denied = call_chrome(
        host,
        "get_network_request",
        json!({
            "pageId":page,"reqid":post_id,"responseFilePath":outside.path()
        }),
    )
    .await;
    assert_eq!(denied.is_error, Some(true), "{:?}", denied.content);
    let unselected = call_chrome(host, "get_network_request", json!({"pageId":page})).await;
    assert_ne!(unselected.is_error, Some(true));
    Ok(json!({
        "method":post["method"],"status":post["status"],
        "requestBody":post["requestBody"],"responseBody":post["responseBody"],
        "redirectStatus":redirect["redirectChain"][0]["status"]
    }))
}

async fn invoke(host: &Host, tool: &str, args: Value) -> Result<Value> {
    let result = call_chrome(host, tool, args).await;
    ensure!(
        result.is_error != Some(true),
        "{tool}: {:?}",
        result.content
    );
    result
        .structured_content
        .with_context(|| format!("{tool} structured output"))
}

struct Server(tokio::task::JoinHandle<std::io::Result<()>>);

impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}
