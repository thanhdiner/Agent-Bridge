use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::{Router, response::Html, routing::get};
use serde_json::{Value, json};
use tokio::{net::TcpListener, time::sleep};

use super::{Browser, Host, call_chrome, profile_endpoint};

pub(super) async fn run(host: &Host, inspector: &Browser, headed: bool) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let app = Router::new()
        .route("/one", get(|| async { Html("<title>First page</title>") }))
        .route("/two", get(|| async {
            Html("<title>Second page</title><script>if(window.bridgeInit) document.title += ' with init';</script>")
        }))
        .route("/dialog", get(|| async {
            Html("<title>Waiting for dialog</title><script>document.title = 'Dialog: ' + prompt('Name', 'default');</script>")
        }))
        .route("/leave", get(|| async {
            Html("<title>Beforeunload</title><button style='position:fixed;inset:0'>Activate</button><script>document.onclick=()=>{window.onbeforeunload=event=>{event.preventDefault(); event.returnValue=true;};document.title='Beforeunload armed';};</script>")
        }))
        .route("/storage", get(|| async {
            Html("<title>Storage</title><script>const seed = new URLSearchParams(location.search).get('seed'); if(seed) localStorage.setItem('seed',seed); document.title = 'Storage: ' + (localStorage.getItem('seed') ?? 'empty');</script>")
        }))
        .route("/slow", get(|| async {
            sleep(Duration::from_secs(2)).await;
            Html("<title>Slow page</title>")
        }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let _guard = Server(server);
    let one = format!("{origin}/one");
    let two = format!("{origin}/two");
    let opened = call_chrome(host, "new_page", json!({"url":one,"background":true})).await;
    let page = selected(result(opened)?).context("new_page must select the opened tab")?;
    let id = &page["id"];
    assert_eq!(page["url"], one);
    assert_eq!(page["title"], "First page");
    if headed {
        let targets = inspector
            .execute("ChromeTargetsListCommand", json!({}))
            .await
            .map_err(|error| anyhow::anyhow!(error.message().to_owned()))?;
        let target = targets["targets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|target| target["url"] == one)
            .context("the new Chrome tab is open")?;
        let visibility = inspector
            .execute(
                "ChromeTargetEvaluateCommand",
                json!({"targetId":target["targetId"],"function":"() => document.visibilityState"}),
            )
            .await
            .map_err(|error| anyhow::anyhow!(error.message().to_owned()))?;
        assert_eq!(visibility["value"], "hidden");
    }

    let loaded = call_chrome(
        host,
        "navigate_page",
        json!({
            "pageId":id,"url":two,"initScript":"window.bridgeInit=true"
        }),
    )
    .await;
    assert_eq!(
        selected(result(loaded)?).unwrap()["title"],
        "Second page with init"
    );

    for (kind, expected) in [("back", one.as_str()), ("forward", two.as_str())] {
        let history = call_chrome(host, "navigate_page", json!({"pageId":id,"type":kind})).await;
        assert_eq!(selected(result(history)?).unwrap()["url"], expected);
    }
    let anchor = format!("{two}#anchor");
    let hash = call_chrome(host, "navigate_page", json!({"pageId":id,"url":anchor})).await;
    assert_eq!(selected(result(hash)?).unwrap()["url"], anchor);
    let history = call_chrome(host, "navigate_page", json!({"pageId":id,"type":"back"})).await;
    assert_eq!(selected(result(history)?).unwrap()["url"], two);
    let reloaded = call_chrome(
        host,
        "navigate_page",
        json!({
            "pageId":id,"type":"reload","ignoreCache":true
        }),
    )
    .await;
    assert_eq!(selected(result(reloaded)?).unwrap()["title"], "Second page");
    eprintln!("Chrome navigated by URL, back, forward, fragment, and reload; initScript ran once");

    let len = |result: Value| result["pages"].as_array().unwrap().len();
    let list = call_chrome(host, "list_pages", json!({})).await;
    let count = len(result(list)?);
    let failed = call_chrome(
        host,
        "new_page",
        json!({
            "url":format!("{origin}/slow"),"timeout":100
        }),
    )
    .await;
    assert_eq!(failed.is_error, Some(true), "{:?}", failed.content);
    assert!(format!("{:?}", failed.content).contains("timed out"));
    let list = call_chrome(host, "list_pages", json!({})).await;
    assert_eq!(len(result(list)?), count);
    let restricted = call_chrome(
        host,
        "navigate_page",
        json!({"pageId":id,"url":"view-source:chrome://settings/"}),
    )
    .await;
    assert_eq!(restricted.is_error, Some(true));
    eprintln!("Chrome timed out a slow tab and removed it; restricted Chrome URLs were rejected");

    let dialog_url = format!("{origin}/dialog");
    let blocked = call_chrome(host, "navigate_page", json!({"pageId":id,"url":dialog_url})).await;
    assert!(format!("{:?}", blocked.content).contains("Call handle_dialog"));
    result(blocked)?;
    let accepted = call_chrome(
        host,
        "handle_dialog",
        json!({
            "pageId":id,"action":"accept","promptText":"AgentBridge"
        }),
    )
    .await;
    result(accepted)?;
    wait_for_title(host, "Dialog: AgentBridge").await?;
    eprintln!("Chrome surfaced and answered the page's actual JavaScript prompt");

    let leave = format!("{origin}/leave");
    result(call_chrome(host, "navigate_page", json!({"pageId":id,"url":leave})).await)?;
    result(
        call_chrome(
            host,
            "select_page",
            json!({"pageId":id,"bringToFront":true}),
        )
        .await,
    )?;
    inspector
        .with_targets(profile_endpoint, async |connection, targets| {
            let target = targets
                .iter()
                .find(|target| target["url"] == leave.as_str())
                .unwrap();
            let session = connection
                .attach(target["targetId"].as_str().unwrap())
                .await?;
            let armed = connection
                .send(
                    "Runtime.evaluate",
                    json!({
                        "expression":"document.querySelector('button').click(); [!!window.onbeforeunload, navigator.userActivation.hasBeenActive]",
                        "userGesture":true,
                        "returnByValue":true
                    }),
                    Some(&session),
                )
                .await?;
            assert_eq!(armed["result"]["value"], json!([true, true]), "{armed}");
            connection.detach(&session).await
        })
        .await
        .map_err(|error| anyhow::anyhow!(error.message().to_owned()))?;
    wait_for_title(host, "Beforeunload armed").await?;
    let dismissed = call_chrome(
        host,
        "navigate_page",
        json!({
            "pageId":id,"url":one,"handleBeforeUnload":"dismiss"
        }),
    )
    .await;
    assert!(format!("{:?}", dismissed.content).contains("Navigation canceled"));
    assert_eq!(selected(result(dismissed)?).unwrap()["url"], leave);
    let accepted = call_chrome(host, "navigate_page", json!({"pageId":id,"url":one})).await;
    assert!(format!("{:?}", accepted.content).contains("Accepted a beforeunload dialog"));
    assert_eq!(selected(result(accepted)?).unwrap()["url"], one);
    eprintln!("Chrome verified both dismiss and default accept for beforeunload");

    for (name, query, title) in [
        ("shared-test", "?seed=blue", "Storage: blue"),
        ("shared-test", "", "Storage: blue"),
        ("separate-test", "", "Storage: empty"),
    ] {
        let opened = call_chrome(
            host,
            "new_page",
            json!({
                "url":format!("{origin}/storage{query}"),"isolatedContext":name
            }),
        )
        .await;
        let page = selected(result(opened)?).unwrap();
        assert_eq!(page["isolatedContext"], name);
        assert_eq!(page["title"], title);
    }
    eprintln!("Chrome kept local storage within its named browser context");
    Ok(())
}

fn result(result: rmcp::model::CallToolResult) -> Result<Value> {
    ensure!(result.is_error != Some(true), "{:?}", result.content);
    result
        .structured_content
        .context("expected Chrome page list")
}

fn selected(result: Value) -> Option<Value> {
    result["pages"]
        .as_array()?
        .iter()
        .find(|page| page["selected"] == true)
        .cloned()
}

async fn wait_for_title(host: &Host, title: &str) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let pages = result(call_chrome(host, "list_pages", json!({})).await)?;
            if pages["pages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|page| page["title"] == title)
            {
                return Ok(());
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .with_context(|| format!("Chrome did not show {title:?}"))?
}

struct Server(tokio::task::JoinHandle<std::io::Result<()>>);

impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}
