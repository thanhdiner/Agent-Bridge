use std::{env, fs, path::PathBuf};

use anyhow::{Context, Result, ensure};
use axum::{Router, response::Html, routing::get};
use rmcp::model::CallToolResult;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::{Browser, Host, call_chrome};

pub(super) async fn run(host: &Host, inspector: &Browser) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let port = address.port();
    let router = Router::new()
        .route("/", get(move || async move {
            Html(format!(r#"<!doctype html><title>Chrome input parity</title>
              <meta name="viewport" content="width=device-width, initial-scale=1">
              <button id="counter">Count clicks</button>
              <button id="hover">Hover target</button>
              <input id="editor" aria-label="Keyboard editor">
              <input id="recipient" aria-label="Recipient field" value="pre">
              <textarea id="note" aria-label="Note field"></textarea>
              <input id="remember" type="checkbox" aria-label="Remember choice">
              <select id="plan" aria-label="Choose plan"><option value="basic">Basic</option><option value="full">Full plan</option></select>
              <input id="direct" type="file" aria-label="Direct upload" multiple>
              <button id="proxy">Open file chooser</button><input id="hiddenUpload" type="file" hidden>
              <div style="display:flex; gap:60px; margin:4px">
                <button id="dragSource" draggable="true">Drag source</button>
                <button id="dropTarget" style="width:150px; height:30px">Drop target</button>
              </div>
              <button id="remoteDrop" style="position:absolute; top:1200px; left:240px; width:150px; height:30px">Offscreen drop target</button>
              <button id="dialog">Open test dialog</button>
              <iframe title="Remote inputs" src="http://localhost:{port}/child"></iframe>
              <p id="covered">Placeholder</p>
              <button id="blocked" style="position:absolute;top:270px;left:10px;width:100px;height:50px">Covered button</button>
              <div aria-hidden="true" style="position:absolute;top:270px;left:10px;width:100px;height:50px;z-index:3"></div>
              <script>
                window.events = [];
                window.heapFixture = ['agentbridge', 'heap', 'rust-parity', '7140'].join('/');
                counter.onclick = (event) => events.push(['click',event.detail]);
                counter.ondblclick = () => events.push(['double']);
                hover.onmouseenter = () => events.push(['hover']);
                editor.onkeydown = (event) => events.push(['key',event.key,event.ctrlKey,event.shiftKey]);
                editor.oninput = (event) => events.push(['input',event.data]);
                recipient.oninput = (event) => events.push(['recipient',event.data,recipient.value]);
                note.oninput = () => events.push(['note-input',note.value.length]);
                note.onchange = () => events.push(['note-change',note.value.length]);
                remember.onchange = () => events.push(['remember',remember.checked]);
                plan.onchange = () => events.push(['plan',plan.value]);
                direct.onchange = () => events.push(['direct', ...Array.from(direct.files, file => file.name)]);
                hiddenUpload.onchange = () => events.push(['chooser', ...Array.from(hiddenUpload.files, file => file.name)]);
                proxy.onclick = () => hiddenUpload.click();
                dragSource.ondragstart = (event) => {{ event.dataTransfer.setData('text/plain','drag fixture'); events.push(['dragstart']); }};
                dragSource.ondragend = () => events.push(['dragend']);
                dropTarget.ondragover = (event) => event.preventDefault();
                dropTarget.ondrop = (event) => {{ event.preventDefault(); events.push(['drop',event.dataTransfer.getData('text/plain')]); }};
                remoteDrop.ondragover = (event) => event.preventDefault();
                remoteDrop.ondrop = (event) => {{ event.preventDefault(); events.push(['offscreen drop',event.dataTransfer.getData('text/plain')]); }};
                dialog.onclick = () => {{ alert('Only the isolated test tab'); events.push(['dismissed']); }};
                blocked.onclick = () => events.push(['should not click']);
                addEventListener('message',event => {{ if (event.data === 'remote click') events.push(['remote click']); }});
              </script>"#))
        }))
        .route("/child", get(|| async { Html(r#"<!doctype html><button onclick="parent.postMessage('remote click','*')">Remote button</button>"#) }))
        .route("/headers", get(|headers: axum::http::HeaderMap| async move {
            let header = |name| headers.get(name).and_then(|value| value.to_str().ok()).unwrap_or_default().to_owned();
            axum::Json(json!({"extra":header("x-agentbridge-fixture"),"ua":header("user-agent")}))
        }));
    let task = tokio::spawn(async move { axum::serve(listener, router).await });
    let _server = Server(task);
    let rust = exercise(
        host,
        inspector,
        &format!("http://{address}/?runtime=rust"),
        true,
    )
    .await?;
    if let Some(node) = node_host()? {
        let legacy = exercise(
            &node,
            inspector,
            &format!("http://{address}/?runtime=node"),
            false,
        )
        .await?;
        assert_eq!(
            rust, legacy,
            "observable browser input events differ from Chrome DevTools 1.14.0"
        );
        eprintln!(
            "Rust and Node emitted the same click, hover, keyboard, form, drag and file chooser events on Chrome"
        );
    }
    Ok(())
}

pub(super) fn node_host() -> Result<Option<Host>> {
    let Some(root) = env::var_os("AGENTBRIDGE_TEST_EXTERNAL_ROOT") else {
        return Ok(None);
    };
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(PathBuf::from(root).join("providers.json"))?)?;
    let installed = &manifest["Servers"]["chrome-devtools"];
    ensure!(
        installed["Version"] == "1.14.0",
        "expected the pinned provider"
    );
    let endpoint = crate::chrome::profile_endpoint()
        .map_err(|error| anyhow::anyhow!(error.message().to_owned()))?;
    let config: crate::Config = serde_json::from_value(json!({"externalMcp":{
        "enabled":["chrome-devtools"],
        "servers":{"chrome-devtools":{
            "command":installed["Command"],
            "args":[installed["EntryPoint"],"--wsEndpoint",endpoint,"--no-usage-statistics",
                    "--no-performance-crux","--experimentalStructuredContent"]
        }}
    }}))?;
    Ok(Some(Host::new(&config.external_mcp, &[])))
}

async fn exercise(host: &Host, inspector: &Browser, url: &str, rust: bool) -> Result<Value> {
    let opened = call_chrome(host, "new_page", json!({"url":url})).await;
    let page_id = data(opened)?["pages"]
        .as_array()
        .context("page list")?
        .iter()
        .find(|page| page["url"] == url)
        .context("fixture tab")?["id"]
        .clone();
    let tree = data(call_chrome(host, "take_snapshot", json!({"pageId":page_id})).await)?;
    let uid = |name| {
        find(&tree["snapshot"], name)
            .with_context(|| format!("snapshot element {name}"))
            .map(|node| &node["id"])
    };
    let hovered = call_chrome(
        host,
        "hover",
        json!({"pageId":page_id,"uid":uid("Hover target")?,"includeSnapshot":true}),
    )
    .await;
    assert!(data(hovered)?.get("snapshot").is_some());
    for (name, double) in [
        ("Count clicks", false),
        ("Count clicks", true),
        ("Remote button", false),
        ("Keyboard editor", false),
    ] {
        success(
            call_chrome(
                host,
                "click",
                json!({"pageId":page_id,"uid":uid(name)?,"dblClick":double}),
            )
            .await,
        )?;
    }
    success(
        call_chrome(
            host,
            "type_text",
            json!({"pageId":page_id,"text":"aé😀","submitKey":"Enter"}),
        )
        .await,
    )?;
    success(
        call_chrome(
            host,
            "press_key",
            json!({"pageId":page_id,"key":"Control+Shift+A"}),
        )
        .await,
    )?;
    success(
        call_chrome(
            host,
            "press_key",
            json!({"pageId":page_id,"key":"Control++"}),
        )
        .await,
    )?;
    let invalid = call_chrome(
        host,
        "press_key",
        json!({"pageId":page_id,"key":"Ctrl+unrecognized"}),
    )
    .await;
    assert_eq!(invalid.is_error, Some(true));
    let filled = call_chrome(host, "fill", json!({
        "pageId":page_id, "uid":uid("Recipient field")?, "value":"prefix", "includeSnapshot":true
    })).await;
    assert!(data(filled)?.get("snapshot").is_some());
    let note = "abcdef0123456789".repeat(8);
    success(
        call_chrome(
            host,
            "fill_form",
            json!({"pageId":page_id, "elements":[
                {"uid":uid("Note field")?,"value":note},
                {"uid":uid("Remember choice")?,"value":"true"},
                {"uid":uid("Choose plan")?,"value":"Full plan"}
            ]}),
        )
        .await,
    )?;
    let dragged = call_chrome(
        host,
        "drag",
        json!({"pageId":page_id,"from_uid":uid("Drag source")?,"to_uid":uid("Drop target")?,"includeSnapshot":true}),
    )
    .await;
    assert!(data(dragged)?.get("snapshot").is_some());
    let directory = tempfile::tempdir()?;
    let first = directory.path().join("sample.txt");
    let second = directory.path().join("sample-two.txt");
    fs::write(&first, "first browser fixture")?;
    fs::write(&second, "second browser fixture")?;
    let outside = tempfile::NamedTempFile::new_in(env::current_dir()?)?;
    let forbidden = call_chrome(
        host,
        "upload_file",
        json!({"pageId":page_id,"uid":uid("Direct upload")?,"filePaths":[outside.path()]}),
    )
    .await;
    assert_eq!(forbidden.is_error, Some(true), "{:?}", forbidden.content);
    let direct = call_chrome(
        host,
        "upload_file",
        json!({"pageId":page_id,"uid":uid("Direct upload")?,"filePaths":[first,second],"includeSnapshot":true}),
    )
    .await;
    assert!(data(direct)?.get("snapshot").is_some());
    success(
        call_chrome(
            host,
            "upload_file",
            json!({"pageId":page_id,"uid":uid("Open file chooser")?,"filePaths":[second]}),
        )
        .await,
    )?;
    if rust {
        let blocked = call_chrome(
            host,
            "click",
            json!({"pageId":page_id,"uid":uid("Covered button")?}),
        )
        .await;
        assert_eq!(blocked.is_error, Some(true), "{:?}", blocked.content);
    }
    let dialog = call_chrome(
        host,
        "click",
        json!({"pageId":page_id,"uid":uid("Open test dialog")?}),
    )
    .await;
    let text = success(dialog)?;
    assert!(format!("{:?}", text.content).contains("opened a dialog"));
    success(
        call_chrome(
            host,
            "handle_dialog",
            json!({"pageId":page_id,"action":"dismiss"}),
        )
        .await,
    )?;

    let targets = inspector
        .execute("ChromeTargetsListCommand", json!({"urlContains":url}))
        .await
        .map_err(|error| anyhow::anyhow!(error.message().to_owned()))?;
    let target = &targets["targets"][0]["targetId"];
    let observed = inspector.execute("ChromeTargetEvaluateCommand", json!({
        "targetId":target,"function":"() => ({ events: window.events, value: editor.value, recipient: recipient.value, note: note.value, remember: remember.checked, plan: plan.value })"
    })).await.map_err(|error| anyhow::anyhow!(error.message().to_owned()))?["value"].clone();
    assert_eq!(observed["value"], "aé😀");
    assert_eq!(observed["recipient"], "prefix");
    assert_eq!(observed["note"], note);
    assert_eq!(observed["remember"], true);
    assert_eq!(observed["plan"], "full");
    for event in [
        json!(["hover"]),
        json!(["double"]),
        json!(["remote click"]),
        json!(["dragstart"]),
        json!(["drop", "drag fixture"]),
        json!(["dragend"]),
        json!(["direct", "sample.txt", "sample-two.txt"]),
        json!(["chooser", "sample-two.txt"]),
        json!(["dismissed"]),
    ] {
        assert!(
            observed["events"].as_array().unwrap().contains(&event),
            "{observed}"
        );
    }
    assert!(
        !observed["events"]
            .as_array()
            .unwrap()
            .contains(&json!(["should not click"]))
    );
    if rust {
        success(call_chrome(
            host,
            "drag",
            json!({"pageId":page_id,"from_uid":uid("Drag source")?,"to_uid":uid("Offscreen drop target")?}),
        ).await)?;
        let events = inspector
            .execute(
                "ChromeTargetEvaluateCommand",
                json!({
                    "targetId":target,"function":"() => window.events.slice(-3)"
                }),
            )
            .await
            .map_err(|error| anyhow::anyhow!(error.message().to_owned()))?;
        assert_eq!(
            events["value"],
            json!([
                ["dragstart"],
                ["offscreen drop", "drag fixture"],
                ["dragend"]
            ])
        );
    }
    verify_heap(host, &page_id, directory.path(), outside.path()).await?;
    verify_evaluation(
        host,
        &page_id,
        uid("Count clicks")?,
        uid("Remote button")?,
        directory.path(),
        outside.path(),
    )
    .await?;
    verify_emulation(host, &page_id).await?;
    success(call_chrome(host, "close_page", json!({"pageId":page_id})).await)?;
    Ok(observed)
}

async fn verify_emulation(host: &Host, page_id: &Value) -> Result<()> {
    let baseline = read_script(host, page_id, "() => navigator.userAgent").await?;
    let reply = success(call_chrome(host, "emulate", json!({
        "pageId":page_id, "cpuThrottlingRate":2, "geolocation":"10.77,106.69",
        "userAgent":"AgentBridge fixture", "colorScheme":"dark", "forcedColors":"active",
        "prefersContrast":"more", "prefersReducedMotion":"reduce", "viewport":"700x400x2,mobile,touch,landscape",
        "extraHttpHeaders":"{\"X-AgentBridge-Fixture\":\"present\"}"
    })).await)?;
    assert!(response_text(&reply).contains("Emulation configured successfully"));
    let observed = read_script(host, page_id, r#"async () => ({
        screen: [screen.width, screen.height, devicePixelRatio, navigator.maxTouchPoints > 0, screen.orientation.type],
        media: ['(prefers-color-scheme: dark)', '(forced-colors: active)', '(prefers-contrast: more)',
                '(prefers-reduced-motion: reduce)'].map(query => matchMedia(query).matches),
        headers: await fetch('/headers', {cache:'no-store'}).then(response => response.json()),
        ua: navigator.userAgent
    })"#).await?;
    assert_eq!(
        observed["screen"],
        json!([700, 400, 2, true, "landscape-primary"])
    );
    assert_eq!(observed["media"], json!([true, true, true, true]));
    assert_eq!(
        observed["headers"],
        json!({"extra":"present","ua":"AgentBridge fixture"})
    );
    assert_eq!(observed["ua"], "AgentBridge fixture");

    for invalid in [
        json!({"pageId":page_id,"viewport":"12x8,teleport"}),
        json!({"pageId":page_id,"cpuThrottlingRate":0}),
        json!({"pageId":page_id,"geolocation":"94,0"}),
        json!({"pageId":page_id,"extraHttpHeaders":"{\"x-broken\":1}"}),
    ] {
        let invalid = call_chrome(host, "emulate", invalid).await;
        assert_eq!(invalid.is_error, Some(true), "{:?}", invalid.content);
    }
    assert_eq!(
        read_script(host, page_id, "() => navigator.userAgent").await?,
        "AgentBridge fixture"
    );
    success(call_chrome(host, "emulate", json!({"pageId":page_id})).await)?;
    success(
        call_chrome(
            host,
            "emulate",
            json!({"pageId":page_id,"networkConditions":"Offline"}),
        )
        .await,
    )?;
    let offline = read_script(host, page_id,
        "async () => [navigator.onLine, await fetch('/headers',{cache:'no-store'}).then(() => true, () => false)]",
    ).await?;
    assert_eq!(offline, json!([false, false]));
    success(call_chrome(host, "emulate", json!({"pageId":page_id})).await)?;
    success(
        call_chrome(
            host,
            "navigate_page",
            json!({"pageId":page_id,"type":"reload"}),
        )
        .await,
    )?;
    let restored = read_script(
        host,
        page_id,
        r#"async () => ({
        online:navigator.onLine, ua:navigator.userAgent,
        headers:await fetch('/headers',{cache:'no-store'}).then(response => response.json())
    })"#,
    )
    .await?;
    assert_eq!(restored["online"], true);
    assert_eq!(restored["ua"], baseline);
    assert_eq!(restored["headers"]["extra"], "present");
    success(
        call_chrome(
            host,
            "emulate",
            json!({"pageId":page_id,"extraHttpHeaders":""}),
        )
        .await,
    )?;
    assert_eq!(read_script(host, page_id,
        "async () => (await fetch('/headers',{cache:'no-store'}).then(response => response.json())).extra",
    ).await?, "");
    eprintln!("Verified viewport, media, user agent, offline, and header persistence and reset");
    Ok(())
}

async fn read_script(host: &Host, page_id: &Value, function: &str) -> Result<Value> {
    let result = success(
        call_chrome(
            host,
            "evaluate_script",
            json!({
                "pageId":page_id,"function":function,"waitForStableDom":false
            }),
        )
        .await,
    )?;
    let text = response_text(&result);
    let (_, block) = text
        .split_once("```json\n")
        .context("script result block")?;
    let (returned, _) = block.split_once("\n```").context("script block end")?;
    Ok(serde_json::from_str(returned)?)
}

async fn verify_evaluation(
    host: &Host,
    page_id: &Value,
    main_uid: &Value,
    frame_uid: &Value,
    directory: &std::path::Path,
    outside: &std::path::Path,
) -> Result<()> {
    for (args, expected) in [
        (
            json!({"pageId":page_id, "function":"async () => ({title:document.title, result:await Promise.resolve(42)})", "waitForStableDom":false}),
            json!({"title":"Chrome input parity","result":42}),
        ),
        (
            json!({"pageId":page_id, "function":"(el) => [el.textContent, window.location.pathname];", "args":[frame_uid]}),
            json!(["Remote button", "/child"]),
        ),
        (
            json!({"pageId":page_id, "function":"() => prompt('isolated fixture', 'default')", "dialogAction":"xin chào"}),
            json!("xin chào"),
        ),
        (
            json!({"pageId":page_id, "function":"() => confirm('isolated fixture')", "dialogAction":"dismiss"}),
            json!(false),
        ),
    ] {
        let result = success(call_chrome(host, "evaluate_script", args).await)?;
        let text = response_text(&result);
        let (_, block) = text
            .split_once("```json\n")
            .context("script result block")?;
        let (returned, _) = block.split_once("\n```").context("script block end")?;
        assert_eq!(serde_json::from_str::<Value>(returned)?, expected);
    }

    let path = directory.join("evaluate-fixture.js");
    fs::write(
        &path,
        "window.agentbridgeFixture = 'fixture'; ({fromFile: window.agentbridgeFixture})",
    )?;
    let requested_output = directory.join("evaluate-result.txt");
    let expected_output = requested_output.with_extension("json");
    let source = url::Url::from_file_path(path).map_err(|_| anyhow::anyhow!("fixture file URL"))?;
    let saved = success(call_chrome(host, "evaluate_script", json!({
        "pageId":page_id, "format":"script", "sourcePath":source.as_str(), "filePath":requested_output
    })).await)?;
    assert!(response_text(&saved).contains("Script ran on page. Output saved to"));
    assert!(!requested_output.exists());
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(expected_output)?)?,
        json!({"fromFile":"fixture"})
    );

    for (args, expected_message) in [
        (
            json!({"pageId":page_id, "function":"() => null", "args":[main_uid,frame_uid]}),
            Some("different frames"),
        ),
        (
            json!({"pageId":page_id, "format":"script", "function":"1", "args":[main_uid]}),
            Some("args cannot be used"),
        ),
        (json!({"pageId":page_id, "sourcePath":outside}), None),
        (
            json!({"pageId":page_id, "function":"() => 1", "filePath":outside}),
            None,
        ),
        (
            json!({"pageId":page_id, "function":"() => { throw 'fixture-rejection'; }"}),
            Some("fixture-rejection"),
        ),
    ] {
        let failure = call_chrome(host, "evaluate_script", args).await;
        assert_eq!(failure.is_error, Some(true), "{:?}", failure.content);
        if let Some(message) = expected_message {
            assert!(
                response_text(&failure).contains(message),
                "{:?}",
                failure.content
            );
        }
    }
    eprintln!("Verified script results, cross-frame checks, dialog actions, and scoped file I/O");
    Ok(())
}

fn response_text(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|part| part.as_text().map(|part| part.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n")
}

async fn verify_heap(
    host: &Host,
    page_id: &Value,
    directory: &std::path::Path,
    outside: &std::path::Path,
) -> Result<()> {
    let forbidden = call_chrome(
        host,
        "take_heapsnapshot",
        json!({"pageId":page_id,"filePath":outside}),
    )
    .await;
    assert_eq!(forbidden.is_error, Some(true), "{:?}", forbidden.content);
    let requested = directory.join("profile.json");
    let expected = requested.with_extension("heapsnapshot");
    fs::write(&expected, "previous snapshot")?;
    let capture = success(
        call_chrome(
            host,
            "take_heapsnapshot",
            json!({"pageId":page_id,"filePath":requested}),
        )
        .await,
    )?;
    let canonical = fs::canonicalize(&expected)?;
    assert!(
        capture.content.iter().any(|part| {
            part.as_text().is_some_and(|part| {
                part.text
                    .lines()
                    .filter_map(|line| line.strip_prefix("Heap snapshot saved to "))
                    .any(|path| fs::canonicalize(path).is_ok_and(|path| path == canonical))
            })
        }),
        "{:?}",
        capture.content
    );
    assert!(!requested.exists());
    let heap: Value = serde_json::from_reader(std::io::BufReader::new(fs::File::open(expected)?))?;
    let meta = &heap["snapshot"]["meta"];
    let fields = meta["node_fields"]
        .as_array()
        .context("V8 heap node fields")?;
    assert!(fields.iter().any(|field| field == "self_size"));
    let nodes = heap["nodes"].as_array().context("V8 heap node data")?;
    assert_eq!(
        nodes.len() / fields.len(),
        heap["snapshot"]["node_count"].as_u64().unwrap() as usize
    );
    let strings = heap["strings"].as_array().context("V8 heap string table")?;
    assert!(
        strings
            .iter()
            .any(|string| string == "agentbridge/heap/rust-parity/7140")
    );
    eprintln!("Verified a V8 heap file with the fixture's JS state and temp path restrictions");
    Ok(())
}

fn success(result: CallToolResult) -> Result<CallToolResult> {
    ensure!(result.is_error != Some(true), "{:?}", result.content);
    Ok(result)
}

fn data(result: CallToolResult) -> Result<Value> {
    success(result)?
        .structured_content
        .context("structured Chrome response")
}

fn find<'a>(tree: &'a Value, name: &str) -> Option<&'a Value> {
    if tree["name"] == name {
        return Some(tree);
    }
    tree["children"]
        .as_array()?
        .iter()
        .find_map(|child| find(child, name))
}

struct Server(tokio::task::JoinHandle<std::io::Result<()>>);

impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}
