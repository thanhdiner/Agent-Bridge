use std::{env, io::Cursor, path::PathBuf};

use anyhow::{Context, Result, ensure};
use axum::{Router, response::Html, routing::get};
use base64::{Engine, engine::general_purpose::STANDARD};
use rmcp::model::CallToolResult;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::{Host, call_chrome};

pub(super) async fn run(host: &Host) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let port = address.port();
    let app = Router::new()
        .route("/", get(move || async move { Html(format!(r#"<!doctype html>
          <title>Inspection fixture</title>
          <style>body{{margin:0}} button{{width:120px;height:40px}} iframe{{display:block}} .gap{{height:850px}}</style>
          <h1>Inspection fixture</h1><button aria-label="Fixture accessible action">Click me</button>
          <span style="display:none">Invisible fixture text</span>
          <iframe src="/same" title="Same origin fixture"></iframe>
          <iframe src="http://localhost:{port}/other" title="Cross origin fixture"></iframe>
          <div class="gap"></div><p>End of page</p>"#)) }))
        .route("/same", get(|| async { Html("<title>Same frame</title><p>Same frame marker</p>") }))
        .route("/other", get(|| async { Html("<title>Cross frame</title><button style='width:93px;height:31px'>Cross frame marker</button>") }))
        .route("/next", get(|| async { Html("<title>Different document</title><h2>Another document</h2>") }));
    let serving = tokio::spawn(async move { axum::serve(listener, app).await });
    let _server = Server(serving);
    let opened = call_chrome(
        host,
        "new_page",
        json!({"url":format!("http://{address}/")}),
    )
    .await;
    let page_id = result(opened)?["pages"]
        .as_array()
        .context("pages")?
        .iter()
        .find(|page| page["selected"] == true)
        .context("selected page")?["id"]
        .clone();
    let capture = call_chrome(host, "take_snapshot", json!({"pageId":page_id})).await;
    let first = result(capture)?;
    let tree = &first["snapshot"];
    assert_eq!(tree["role"], "RootWebArea");
    let uid = node(tree, "Fixture accessible action").context("named button")?["id"].clone();
    let same = node(tree, "Same frame marker").context("same-origin frame in snapshot")?;
    assert!(same["id"].is_string());
    let other = node(tree, "Cross frame marker")
        .with_context(|| format!("cross-origin frame in snapshot: {tree}"))?["id"]
        .clone();
    assert!(other.is_string());
    let captured_again = call_chrome(
        host,
        "take_snapshot",
        json!({"pageId":page_id,"verbose":true}),
    )
    .await;
    let second = result(captured_again)?;
    assert_eq!(
        node(&second["snapshot"], "Fixture accessible action").unwrap()["id"],
        uid
    );
    assert!(second["snapshot"].to_string().len() >= tree.to_string().len());
    eprintln!("Chrome snapshot includes both frames and retains the element UID");

    let waited = call_chrome(
        host,
        "wait_for",
        json!({"pageId":page_id,"text":["unmatched","Fixture accessible action"],"visible":true}),
    )
    .await;
    result(waited)?;
    let hidden = call_chrome(
        host,
        "wait_for",
        json!({"pageId":page_id,"text":["Invisible fixture text"]}),
    )
    .await;
    result(hidden)?;
    let timeout = call_chrome(
        host,
        "wait_for",
        json!({
            "pageId":page_id,"text":["Invisible fixture text"],"visible":true,"timeout":200
        }),
    )
    .await;
    assert_eq!(timeout.is_error, Some(true), "{:?}", timeout.content);
    let frame = call_chrome(
        host,
        "wait_for",
        json!({
            "pageId":page_id,"text":["Cross frame marker"],"visible":true
        }),
    )
    .await;
    result(frame)?;

    let viewport = call_chrome(host, "take_screenshot", json!({"pageId":page_id})).await;
    let viewport = png_size(&viewport)?;
    let full = call_chrome(
        host,
        "take_screenshot",
        json!({"pageId":page_id,"fullPage":true}),
    )
    .await;
    assert!(png_size(&full)?.1 > viewport.1);
    let clipped = call_chrome(
        host,
        "take_screenshot",
        json!({"pageId":page_id,"uid":uid,"omitBackground":true}),
    )
    .await;
    let element_size = png_size(&clipped)?;
    assert!(
        (110..=155).contains(&element_size.0) && (38..=54).contains(&element_size.1),
        "{element_size:?}"
    );
    let frame_clip = call_chrome(
        host,
        "take_screenshot",
        json!({"pageId":page_id,"uid":other}),
    )
    .await;
    let frame_size = png_size(&frame_clip)?;
    assert!(
        (90..=120).contains(&frame_size.0) && (30..=42).contains(&frame_size.1),
        "{frame_size:?}"
    );
    let webp = call_chrome(
        host,
        "take_screenshot",
        json!({"pageId":page_id,"format":"webp","quality":65}),
    )
    .await;
    let image = webp
        .content
        .iter()
        .find_map(|block| block.as_image())
        .context("WebP image")?;
    assert_eq!(image.mime_type, "image/webp");
    assert_eq!(&STANDARD.decode(&image.data)?[8..12], b"WEBP");

    let output = tempfile::tempdir()?;
    let path = output.path().join("nested/img.png");
    let jpeg = call_chrome(
        host,
        "take_screenshot",
        json!({"pageId":page_id,"format":"jpeg","filePath":path}),
    )
    .await;
    ensure!(jpeg.is_error != Some(true), "{:?}", jpeg.content);
    assert!(jpeg.content.iter().all(|block| block.as_image().is_none()));
    assert!(std::fs::read(path.with_extension("jpeg"))?.starts_with(&[0xff, 0xd8]));
    let path = output.path().join("page.log");
    let saved = call_chrome(
        host,
        "take_snapshot",
        json!({"pageId":page_id,"filePath":path}),
    )
    .await;
    let saved = result(saved)?;
    assert_eq!(
        saved["snapshotFilePath"],
        path.with_extension("txt").to_str().unwrap()
    );
    assert!(std::fs::read_to_string(path.with_extension("txt"))?.contains("Cross frame marker"));
    if let Some(root) = env::var_os("AGENTBRIDGE_TEST_EXTERNAL_ROOT") {
        compare_with_node(PathBuf::from(root), address, tree, viewport, element_size).await?;
    }

    let next = call_chrome(
        host,
        "navigate_page",
        json!({"pageId":page_id,"url":format!("http://{address}/next")}),
    )
    .await;
    result(next)?;
    let stale = call_chrome(host, "take_screenshot", json!({"pageId":page_id,"uid":uid})).await;
    assert_eq!(stale.is_error, Some(true));
    eprintln!(
        "Chrome verified text visibility, viewport/full-page/element images, three formats, export and stale UID rejection"
    );
    Ok(())
}

async fn compare_with_node(
    root: PathBuf,
    address: std::net::SocketAddr,
    rust_snapshot: &Value,
    rust_viewport: (u32, u32),
    rust_element: (u32, u32),
) -> Result<()> {
    let manifest: Value = serde_json::from_slice(&std::fs::read(root.join("providers.json"))?)?;
    let installed = &manifest["Servers"]["chrome-devtools"];
    ensure!(
        installed["Version"] == "1.14.0",
        "expected the pinned Chrome DevTools 1.14.0 package"
    );
    let endpoint = crate::chrome::profile_endpoint()
        .map_err(|error| anyhow::anyhow!(error.message().to_owned()))?;
    let config: crate::Config = serde_json::from_value(json!({"externalMcp":{
        "enabled":["chrome-devtools"],
        "servers":{"chrome-devtools":{
            "command":installed["Command"],
            "args":[installed["EntryPoint"],"--wsEndpoint",endpoint,"--no-usage-statistics","--no-performance-crux","--experimentalStructuredContent"]
        }}
    }}))?;
    let node_host = Host::new(&config.external_mcp, &[]);
    let pages = result(call_chrome(&node_host, "list_pages", json!({})).await)?;
    let url = format!("http://{address}/");
    let page_id = &pages["pages"]
        .as_array()
        .context("Node page list")?
        .iter()
        .find(|page| page["url"] == url)
        .context("Node found the same fixture tab")?["id"];
    let original =
        result(call_chrome(&node_host, "take_snapshot", json!({"pageId":page_id})).await)?;
    for label in [
        "Inspection fixture",
        "Fixture accessible action",
        "Same frame marker",
        "Cross frame marker",
    ] {
        let original = node(&original["snapshot"], label)
            .with_context(|| format!("Node snapshot omitted {label}"))?;
        let port =
            node(rust_snapshot, label).with_context(|| format!("Rust snapshot omitted {label}"))?;
        assert_eq!(original["role"], port["role"], "{label}");
    }
    let uid = &node(&original["snapshot"], "Fixture accessible action").unwrap()["id"];
    let viewport = call_chrome(&node_host, "take_screenshot", json!({"pageId":page_id})).await;
    let element = call_chrome(
        &node_host,
        "take_screenshot",
        json!({"pageId":page_id,"uid":uid}),
    )
    .await;
    assert_eq!(png_size(&viewport)?, rust_viewport);
    assert_eq!(png_size(&element)?, rust_element);
    let waited = call_chrome(
        &node_host,
        "wait_for",
        json!({
            "pageId":page_id,"text":["Fixture accessible action"],"visible":true,"timeout":1000
        }),
    )
    .await;
    ensure!(
        node(&result(waited)?["snapshot"], "Fixture accessible action").is_some(),
        "Node returned the matching snapshot"
    );
    eprintln!("Chrome DevTools Node 1.14.0 matched the fixture roles and PNG dimensions");
    Ok(())
}

fn result(result: CallToolResult) -> Result<Value> {
    ensure!(result.is_error != Some(true), "{:?}", result.content);
    result.structured_content.context("structured tool output")
}

fn node<'a>(tree: &'a Value, name: &str) -> Option<&'a Value> {
    if tree["name"] == name {
        return Some(tree);
    }
    tree["children"]
        .as_array()?
        .iter()
        .find_map(|child| node(child, name))
}

fn png_size(result: &CallToolResult) -> Result<(u32, u32)> {
    ensure!(result.is_error != Some(true), "{:?}", result.content);
    let image = result
        .content
        .iter()
        .find_map(|block| block.as_image())
        .context("PNG image")?;
    assert_eq!(image.mime_type, "image/png");
    let decoder = png::Decoder::new(Cursor::new(STANDARD.decode(&image.data)?));
    let png = decoder.read_info()?;
    Ok((png.info().width, png.info().height))
}

struct Server(tokio::task::JoinHandle<std::io::Result<()>>);

impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}
