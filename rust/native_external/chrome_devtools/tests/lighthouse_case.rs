use std::{
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use axum::{Router, http::HeaderMap, response::Html, routing::get};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::chrome::{Browser, profile_endpoint};

use super::super::lighthouse::{Device, Mode, Options};
use super::super::{browser_error, lighthouse, required};
use super::{Host, call_chrome, input_case::node_host};

pub(super) async fn legacy_contract() -> Result<()> {
    let Some(node) = node_host()? else {
        return Ok(());
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let base = format!("http://{address}");
    let mobile_requests = Arc::new(AtomicUsize::new(0));
    let count = mobile_requests.clone();
    let router = Router::new().route("/lighthouse", get(|| async {
        Html(r#"<!doctype html><meta charset="utf-8"><main><h1>Audit fixture</h1>
        <button id="icon"><img id="unnamed-image" width="60" height="30"
        src="data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='60'%20height='30'/%3E%3C/svg%3E"></button>
        <input id="unlabeled"></main>"#)
    })).route("/lighthouse-fixed", get(|| async {
        Html(r#"<!doctype html><html lang="en"><meta charset="utf-8"><title>Audit passed</title>
        <meta name="description" content="Checks with real DOM data"><main><h1>Audit fixture</h1>
        <button id="icon" aria-label="Open details"><img id="named-image" alt="Details" width="60" height="30"
        src="data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='60'%20height='30'/%3E%3C/svg%3E"></button>
        <label for="named">Field description</label><input id="named"></main></html>"#)
    })).route("/lighthouse-mixed", get(|| async {
        Html(r#"<!doctype html><html lang="en"><meta charset="utf-8"><meta name="description" content="Mixed results">
        <main><h1>Audit fixture</h1><input aria-label="Named field"></main></html>"#)
    })).route("/audit-rules", get(|| async {
        Html(r#"<html lang="en"><meta charset="utf-8"><title>Additional rules</title>
        <meta name="description" content="Audit rules"><body><main>
        <iframe id="missing-title" src="/audit-frame"></iframe>
        <form><input id="unnamed-image-button" type="image" src="data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7"></form>
        </main></body></html>"#)
    })).route("/audit-frame", get(|| async {
        Html(r#"<!doctype html><html lang="en"><title>Child</title><p>Child fixture</p></html>"#)
    })).route("/audit-child-owner", get(move || async move {
        Html(format!(r#"<!doctype html><html lang="en"><title>Frame audit</title><meta name="description" content="Iframe fixture">
        <main><iframe id="owner" title="Child controls" src="http://localhost:{}/audit-child"></iframe></main></html>"#, address.port()))
    })).route("/audit-same-origin-owner", get(|| async {
        Html(r#"<!doctype html><html lang="en"><title>Frame audit</title><meta name="description" content="Iframe fixture">
        <main><iframe id="owner" title="Child controls" src="/audit-child"></iframe></main></html>"#)
    })).route("/audit-child", get(|| async {
        Html(r#"<!doctype html><html lang="en"><title>Child</title><input id="unlabeled-in-frame"></html>"#)
    })).route("/llms.txt", get(|headers: HeaderMap| async move {
        let localhost = headers.get("host").and_then(|host| host.to_str().ok()).is_some_and(|host| host.starts_with("localhost:"));
        if localhost {
            "A short document with no heading or link"
        } else {
            "# Local audit fixture\n\n[Read the documentation](/lighthouse-fixed) for the sample site."
        }
    })).route("/audit-hidden", get(|| async {
        Html(r#"<!doctype html><html lang="en"><title>Hidden body</title><meta name="description" content="Hidden">
        <body aria-hidden="true"><main><p>Hidden body fixture</p></main></body></html>"#)
    })).route("/audit-navigation", get(move |headers: HeaderMap| {
        let count = count.clone();
        async move {
            let mobile = headers.get("user-agent").and_then(|agent| agent.to_str().ok())
                .is_some_and(|agent| agent.contains("moto g power"));
            if mobile {
                count.fetch_add(1, Ordering::SeqCst);
            }
            let title = if mobile { "Mobile navigation loaded" } else { "Desktop navigation loaded" };
            Html(format!(r#"<!doctype html><html lang="en"><meta charset="utf-8">
            <meta name="viewport" content="width=device-width, initial-scale=1">
            <meta name="description" content="Navigation fixture">
            <title>{title}</title><main><h1>{title}</h1></main></html>"#))
        }
    }));
    let _server = Server(tokio::spawn(
        async move { axum::serve(listener, router).await },
    ));
    let browser = Browser::default();
    let pass = Some(1.0);
    let fail = Some(0.0);
    for (path, expected, options) in [
        (
            "lighthouse",
            [
                fail, fail, fail, fail, fail, fail, pass, None, None, pass, None,
            ],
            Options::default(),
        ),
        (
            "lighthouse-fixed",
            [
                pass, pass, pass, pass, pass, pass, pass, None, None, pass, None,
            ],
            Options::default(),
        ),
        (
            "lighthouse-mixed",
            [
                fail, pass, None, pass, None, pass, pass, None, None, pass, None,
            ],
            Options::default(),
        ),
        (
            "audit-rules",
            [
                pass, pass, None, None, None, pass, pass, fail, fail, fail, None,
            ],
            Options::default(),
        ),
        (
            "audit-hidden",
            [
                pass, pass, None, None, None, pass, fail, None, None, pass, None,
            ],
            Options::default(),
        ),
        (
            "audit-child-owner",
            [
                pass, pass, None, None, None, pass, pass, pass, None, pass, None,
            ],
            Options::default(),
        ),
        (
            "audit-same-origin-owner",
            [
                pass, pass, None, None, None, pass, pass, pass, None, pass, None,
            ],
            Options::default(),
        ),
        (
            "audit-navigation",
            [
                pass, pass, None, None, None, pass, pass, None, None, pass, pass,
            ],
            Options {
                mode: Mode::Navigation,
                device: Device::Mobile,
            },
        ),
        (
            "audit-navigation",
            [
                pass, pass, None, None, None, pass, pass, None, None, pass, pass,
            ],
            Options {
                mode: Mode::Navigation,
                device: Device::Desktop,
            },
        ),
    ] {
        Box::pin(compare(
            &node,
            &browser,
            &format!("{base}/{path}"),
            expected,
            options,
        ))
        .await?;
    }
    Box::pin(compare(
        &node,
        &browser,
        &format!("http://localhost:{}/lighthouse-fixed", address.port()),
        [
            pass, pass, pass, pass, pass, pass, pass, None, None, pass, None,
        ],
        Options::default(),
    ))
    .await?;
    assert!(
        mobile_requests.load(Ordering::SeqCst) >= 2,
        "both browsers should reload with the mobile UA"
    );
    eprintln!(
        "Twelve Rust rules matched pinned Lighthouse, including same-origin and cross-origin frames, llms.txt, desktop/mobile navigation and report structure"
    );
    Ok(())
}

async fn compare(
    node: &Host,
    browser: &Browser,
    url: &str,
    expected: [Option<f64>; 11],
    options: Options,
) -> Result<()> {
    let baseline_failures = url.ends_with("/lighthouse");
    let opened = call_chrome(node, "new_page", json!({"url":url})).await;
    ensure!(opened.is_error != Some(true), "{:?}", opened.content);
    let page = opened
        .structured_content
        .context("Lighthouse fixture page list")?["pages"]
        .as_array()
        .context("array of page IDs")?
        .iter()
        .find(|page| page["url"] == url)
        .context("Lighthouse fixture page")?["id"]
        .clone();
    let directory = tempfile::tempdir()?;
    let native = browser
        .with_targets(profile_endpoint, async |connection, targets| {
            let target = targets
                .into_iter()
                .find(|page| page["type"] == "page" && page["url"] == url)
                .ok_or_else(|| browser_error("Missing Lighthouse fixture target"))?;
            let target = required(&target, "targetId")?;
            let before = emulation_state(connection, target).await?;
            let report = lighthouse::capture(connection, target, options).await?;
            let mut after = emulation_state(connection, target).await?;
            if after != before {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    while after != before {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        after = emulation_state(connection, target).await?;
                    }
                    Ok::<_, crate::tools::ToolError>(())
                })
                .await;
            }
            assert_eq!(
                after, before,
                "audit must restore viewport, DPR, touch, and user agent"
            );
            Ok(report)
        })
        .await
        .map_err(|error| anyhow::anyhow!(error.message().to_owned()))?;
    let [native_json, native_html] = native
        .save(directory.path())
        .map_err(|error| anyhow::anyhow!(error.message().to_owned()))?;
    let audit = call_chrome(
        node,
        "lighthouse_audit",
        json!({
            "pageId":page, "mode":options.mode, "device":options.device, "outputDirPath":directory.path()
        }),
    )
    .await;
    ensure!(
        audit.is_error != Some(true),
        "legacy Lighthouse audit: {:?}",
        audit.content
    );
    let audit = audit
        .structured_content
        .context("Lighthouse structured output")?;
    let result = &audit["lighthouseResult"];
    assert_eq!(result["summary"]["mode"], json!(options.mode));
    assert_eq!(result["summary"]["device"], json!(options.device));
    assert_eq!(result["summary"]["url"], url);
    let scores = result["summary"]["scores"]
        .as_array()
        .context("Lighthouse categories")?;
    if baseline_failures {
        assert!(scores.iter().any(|entry| entry["id"] == "accessibility"
            && entry["score"].as_f64().is_some_and(|score| score < 1.0)));
    }
    let reports = result["reports"]
        .as_array()
        .context("Lighthouse report paths")?;
    assert_eq!(reports.len(), 2);
    let json_path = reports
        .iter()
        .filter_map(Value::as_str)
        .map(Path::new)
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .context("JSON Lighthouse report")?;
    let html_path = reports
        .iter()
        .filter_map(Value::as_str)
        .map(Path::new)
        .find(|path| path.extension().is_some_and(|ext| ext == "html"))
        .context("HTML Lighthouse report")?;
    let full: Value = serde_json::from_slice(&fs::read(json_path)?)?;
    assert!(full["lighthouseVersion"].as_str().is_some());
    let native = serde_json::from_slice(&fs::read(native_json)?)?;
    let llms_pass = !url.starts_with("http://localhost:");
    compare_reports(&full, &native, expected, baseline_failures, llms_pass)?;
    assert_eq!(native["finalDisplayedUrl"], url);
    assert_eq!(native["gatherMode"], json!(options.mode));
    assert_eq!(
        native["configSettings"]["formFactor"],
        json!(options.device)
    );
    assert!(native["timing"]["total"].as_u64().is_some());
    assert!(native["categories"]["accessibility"]["score"].is_null());
    if url.ends_with("/audit-child-owner") || url.ends_with("/audit-same-origin-owner") {
        let findings = native["agentBridgeCoverage"]["frameFindings"]
            .as_array()
            .context("child frame findings")?;
        let finding = &findings
            .iter()
            .find(|item| item["rule"] == "label")
            .context("child frame label finding")?["node"];
        assert!(
            finding["frameUrl"]
                .as_str()
                .is_some_and(|url| url.ends_with("/audit-child"))
        );
        assert!(
            finding["snippet"]
                .as_str()
                .is_some_and(|snippet| snippet.contains("unlabeled-in-frame"))
        );
        assert!(full["audits"]["label"]["score"].is_null());
    }
    if matches!(options.mode, Mode::Navigation) {
        let observed = &native["observed"];
        let mobile = matches!(options.device, Device::Mobile);
        assert_eq!(observed["responseStatus"], 200);
        assert_eq!(observed["viewportWidth"], if mobile { 412 } else { 1350 });
        assert_eq!(
            observed["devicePixelRatio"],
            if mobile { 1.75 } else { 1.0 }
        );
        assert_eq!(
            observed["userAgent"]
                .as_str()
                .unwrap_or_default()
                .contains("moto g power"),
            mobile
        );
    }
    assert!(fs::read_to_string(html_path)?.contains("Lighthouse"));
    let rendered = fs::read_to_string(native_html)?;
    assert!(rendered.contains("Covered rules only, including accessible child frames"));
    assert!(rendered.contains("image-alt"));
    if baseline_failures {
        assert!(rendered.contains("unnamed-image"));
    }
    let closed = call_chrome(node, "close_page", json!({"pageId":page})).await;
    ensure!(closed.is_error != Some(true), "{:?}", closed.content);
    Ok(())
}

async fn emulation_state(
    connection: &mut crate::chrome::Connection,
    target: &str,
) -> crate::tools::ToolResult<Value> {
    super::super::page::inspect(connection, target, async |connection, frames| {
        let frame = frames.first().ok_or_else(|| browser_error("No frame to verify audit cleanup"))?;
        frame.evaluate(connection, "[innerWidth, innerHeight, devicePixelRatio, navigator.userAgent, navigator.maxTouchPoints]").await
    }).await
}

fn compare_reports(
    reference: &Value,
    native: &Value,
    expected: [Option<f64>; 11],
    baseline_failures: bool,
    llms_pass: bool,
) -> Result<()> {
    let audits = native["audits"].as_object().context("native audits")?;
    let ids = [
        "document-title",
        "html-has-lang",
        "image-alt",
        "label",
        "button-name",
        "meta-description",
        "aria-hidden-body",
        "frame-title",
        "input-image-alt",
        "doctype",
        "http-status-code",
        "llms-txt",
    ];
    assert_eq!(audits.len(), ids.len());
    for category in ["accessibility", "seo", "best-practices", "agentic-browsing"] {
        let references = reference["categories"][category]["auditRefs"]
            .as_array()
            .context("reference weights")?;
        let (mut points, mut total) = (0.0, 0.0);
        for (id, expected) in
            ids.into_iter()
                .zip(
                    expected
                        .into_iter()
                        .chain([Some(if llms_pass { 1.0 } else { 0.0 })]),
                )
        {
            let audit = &audits[id];
            let score = audit["score"].as_f64();
            let original = &reference["audits"][id];
            assert_eq!(
                score,
                original["score"].as_f64(),
                "{id}: {original} != {audit}"
            );
            assert_eq!(score, expected, "{id}");
            let weight = references
                .iter()
                .find(|audit| audit["id"] == id)
                .and_then(|audit| audit["weight"].as_f64())
                .unwrap_or_default();
            if let Some(score) = score {
                assert_eq!(
                    audit["weights"][category].as_f64(),
                    Some(weight),
                    "{id} applicable weight in {category}"
                );
                points += score * weight;
                total += weight;
            } else {
                assert_eq!(weight, 0.0, "{id} inapplicable weight in {category}");
            }
        }
        assert_eq!(
            native["coveredRuleScores"][category].as_f64(),
            Some((points / total * 100.0).round() / 100.0)
        );
    }
    if baseline_failures {
        for (id, marker) in [
            ("image-alt", "unnamed-image"),
            ("html-has-lang", "<html"),
            ("label", "unlabeled"),
            ("button-name", "icon"),
        ] {
            let ours = &audits[id]["details"]["items"][0]["node"];
            let theirs = &reference["audits"][id]["details"]["items"][0]["node"];
            assert!(ours["backendNodeId"].as_i64().is_some());
            for node in [ours, theirs] {
                assert!(
                    node["snippet"]
                        .as_str()
                        .is_some_and(|snippet| snippet.contains(marker)),
                    "{id} expected DOM node: {node}"
                );
                assert!(
                    node["selector"]
                        .as_str()
                        .is_some_and(|selector| !selector.is_empty())
                );
            }
        }
    }
    Ok(())
}

struct Server(tokio::task::JoinHandle<std::io::Result<()>>);
impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}
