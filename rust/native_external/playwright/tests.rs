use std::{env, fs, path::PathBuf};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    response::Html,
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::{Config, external::Host};

use super::{Session, host_code};

#[tokio::test]
#[ignore = "requires pinned Playwright and installed Chrome"]
async fn playwright_storage_state_matches_upstream_on_real_chrome() -> Result<()> {
    let root = PathBuf::from(
        env::var_os("AGENTBRIDGE_TEST_EXTERNAL_ROOT").context("installed Playwright fixture")?,
    );
    let manifest: Value = serde_json::from_slice(&fs::read(root.join("providers.json"))?)?;
    let pinned = &manifest["Servers"]["playwright"];
    ensure!(
        pinned["Version"] == "0.0.86",
        "expected pinned Playwright version"
    );
    let workspace = tempfile::tempdir_in(env::current_dir()?)?;
    let state = workspace.path().join("state.json");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed_requests = requests.clone();
    let fixture = Router::new().route("/", get(move || {
        let observed_requests = observed_requests.clone();
        async move {
            observed_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Html(r#"<!doctype html><script>window.initialStorage = [localStorage.getItem('seed'), document.cookie];</script>"#)
        }
    }));
    let _server = Server(tokio::spawn(
        async move { axum::serve(listener, fixture).await },
    ));
    fs::write(
        &state,
        serde_json::to_vec(&json!({
            "cookies":[{"name":"profile","value":"saved","domain":"127.0.0.1","path":"/",
                "expires":-1,"httpOnly":false,"secure":false,"sameSite":"Lax"}],
            "origins":[{"origin":origin,"localStorage":[{"name":"seed","value":"restored before page script"}]}]
        }))?,
    )?;
    let headed = env::var_os("AGENTBRIDGE_TEST_PLAYWRIGHT_HEADED").is_some();
    let profiles = [crate::files::WorkspaceConfig {
        alias: "fixture".into(),
        path: workspace.path().to_owned(),
        writable: false,
        description: None,
    }];
    let native: Config = serde_json::from_value(json!({"externalMcp":{
        "enabled":["playwright"],"nativePlaywright":true,
        "playwrightProfile":{"storageState":state,"headless":!headed,"executablePath":manifest["Browser"]}
    }}))?;
    let mut args = vec![
        pinned["EntryPoint"].clone(),
        json!("--isolated"),
        json!("--storage-state"),
        json!(state),
        json!("--executable-path"),
        manifest["Browser"].clone(),
    ];
    if !headed {
        args.push(json!("--headless"));
    } else {
        let config = workspace.path().join("headed.json");
        fs::write(
            &config,
            serde_json::to_vec(&json!({
                "browser":{"launchOptions":{"args":["--start-minimized"]}}
            }))?,
        )?;
        args.extend([json!("--config"), json!(config)]);
    }
    let upstream: Config = serde_json::from_value(json!({"externalMcp":{
        "enabled":["playwright"],"servers":{"playwright":{"command":pinned["Command"],
            "workingDirectory":workspace.path(),"args":args}}
    }}))?;
    let native = Host::with_root(&native.external_mcp, &profiles, &root);
    let upstream = Host::with_root(&upstream.external_mcp, &profiles, &root);
    let expected = json!(["restored before page script", "profile=saved", !headed]);
    let value = |reply: &str| -> Result<Value> {
        let result = reply
            .split_once("### Result")
            .context("evaluation result heading")?
            .1;
        let json = result.split_once("\n### ").map_or(result, |(json, _)| json);
        serde_json::from_str(json.trim()).with_context(|| format!("evaluation returned {reply}"))
    };
    for (label, host) in [("upstream", &upstream), ("Rust", &native)] {
        let before = requests.load(std::sync::atomic::Ordering::Relaxed);
        ok(host, "browser_navigate", json!({"url":origin})).await?;
        let observe = json!({"function":"() => [...window.initialStorage, navigator.userAgent.includes('HeadlessChrome')]"});
        let result = ok(host, "browser_evaluate", observe.clone()).await?;
        assert_eq!(value(&result)?, expected, "{label}: {result}");
        ok(
            host,
            "browser_tabs",
            json!({"action":"new","isolatedContext":"independent","url":origin}),
        )
        .await?;
        let result = ok(host, "browser_evaluate", observe).await?;
        assert_eq!(value(&result)?, expected, "{label}: {result}");
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::Relaxed) - before,
            2,
            "{label}: restoring storage must not contact the origin"
        );
        ok(host, "browser_close", json!({})).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires the pinned Playwright manifest and an installed Chrome"]
async fn playwright_navigation_matches_installed_provider_on_real_chrome() -> Result<()> {
    let root = PathBuf::from(
        env::var_os("AGENTBRIDGE_TEST_EXTERNAL_ROOT").context("installed Playwright fixture")?,
    );
    let manifest: Value = serde_json::from_slice(&fs::read(root.join("providers.json"))?)?;
    let pinned = &manifest["Servers"]["playwright"];
    ensure!(
        pinned["Version"] == "0.0.86",
        "expected pinned Playwright version"
    );
    let native_profile = tempfile::tempdir()?;
    let upstream_profile = tempfile::tempdir()?;
    let as_test: Config = serde_json::from_value(json!({
        "externalMcp":{"enabled":["playwright"],"nativePlaywright":true,
            "playwrightProfile":{"headless":true,"executablePath":manifest["Browser"],
                "userDataDir":native_profile.path(),"viewport":{"width":960,"height":700}}}
    }))?;
    let workspace = tempfile::tempdir_in(env::current_dir()?)?;
    let roots = [crate::files::WorkspaceConfig {
        alias: "fixture".into(),
        path: workspace.path().to_owned(),
        writable: true,
        description: None,
    }];
    let native = Host::with_root(&as_test.external_mcp, &roots, &root);
    let output = tempfile::tempdir()?;
    let legacy_config: Config = serde_json::from_value(json!({
        "externalMcp": {
            "enabled":["playwright"],
            "servers":{"playwright":{
                "workingDirectory":workspace.path(),
                "command":pinned["Command"], "args":[pinned["EntryPoint"],"--headless","--user-data-dir",upstream_profile.path(),
                "--executable-path",manifest["Browser"],"--viewport-size","960x700","--output-dir",output.path()]
            }}
        }
    }))?;
    let legacy = Host::with_root(&legacy_config.external_mcp, &[], &root);
    let (native_tools, reference_tools) = tokio::join!(native.catalogs(), legacy.catalogs());
    assert_eq!(native_tools[0].tools.len(), 22);
    for tool in &native_tools[0].tools {
        let reference = reference_tools[0]
            .tools
            .iter()
            .find(|reference| reference.name == tool.name)
            .context("legacy Playwright tool schema")?;
        assert_eq!(tool.input_schema, reference.input_schema, "{}", tool.name);
    }

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let router = Router::new()
        .route("/", get(|| async {
            Html(r#"<!doctype html><title>Playwright parity</title>
            <h1>Playwright fixture</h1><input id="field" aria-label="Fixture field">
            <div id="viewport">initial viewport</div><div id="status">pending marker</div>
            <button id="hover">Fixture hover target</button><div id="hovered"></div>
            <button id="click" data-testid="click-button">Fixture click</button><div id="click-state"></div>
            <div draggable="true" id="source">Drag fixture</div><div id="dest" style="width:180px;height:60px">Drop fixture</div>
            <div id="drop-zone" style="width:180px;height:40px">File drop fixture</div><div id="drop-value"></div>
            <button id="choose">Open fixture chooser</button><input id="upload" type="file" hidden><div id="upload-value"></div>
            <label>Fixture checkbox <input type="checkbox" id="check"></label>
            <input id="radio" type="radio" name="choice"><input id="slider" aria-label="Fixture slider" type="range">
            <select id="choices" aria-label="Fixture options" multiple>
              <option value="basic">Basic</option><option value="full">Full plan</option>
            </select><div id="selection"></div><div id="edit"></div>
            <script>
              const report = () => document.getElementById('viewport').textContent = 'viewport ' + innerWidth + ' by ' + innerHeight;
              window.addEventListener('resize', report);
              report();
              setTimeout(() => document.getElementById('status').textContent = 'ready marker', 750);
              const field = document.querySelector('#field');
              window.fixtureValue = 'real browser state';
              const click = document.querySelector('#click');
              const clickState = document.querySelector('#click-state');
              click.addEventListener('dblclick', event => clickState.textContent = 'double ' + event.shiftKey);
              click.addEventListener('contextmenu', event => { event.preventDefault(); clickState.textContent = 'right ' + event.ctrlKey; });
              document.querySelector('#source').ondragstart = event => event.dataTransfer.setData('text/plain', 'drag result');
              document.querySelector('#dest').ondragover = event => event.preventDefault();
              document.querySelector('#dest').ondrop = event => { event.preventDefault(); event.target.textContent = event.dataTransfer.getData('text/plain'); };
              const upload = document.querySelector('#upload');
              document.querySelector('#choose').onclick = () => upload.click();
              upload.onchange = async () => {
                const file = upload.files[0];
                document.querySelector('#upload-value').textContent = file ? 'uploaded ' + file.name + ': ' + await file.text() : 'no files';
              };
              const dropZone = document.querySelector('#drop-zone');
              dropZone.ondragover = event => event.preventDefault();
              dropZone.ondrop = async event => {
                event.preventDefault();
                const data = event.dataTransfer.getData('text/plain');
                const file = event.dataTransfer.files[0];
                document.querySelector('#drop-value').textContent = data + (file ? ' dropped ' + file.name + ' ' + file.type + ': ' + await file.text() : '');
              };
              let keys = 0;
              field.addEventListener('keydown', () => keys++);
              field.addEventListener('input', () => {
                document.querySelector('#edit').textContent = 'typed ' + field.value + ' keys ' + keys;
              });
              document.querySelector('#hover').addEventListener('mouseenter', () => {
                document.querySelector('#hovered').textContent = 'hover observed';
              });
              document.querySelector('#choices').addEventListener('change', event => {
                const selected = Array.from(event.target.selectedOptions).map(option => option.value);
                document.querySelector('#selection').textContent = 'selected ' + selected.join(' and ');
              });
            </script>"#)
        }))
        .route("/other", get(|| async {
            Html("<!doctype html><title>Other Playwright tab</title><h1>Other fixture page</h1><script>console.info('other-page-info')</script>")
        }))
        .route("/frames", get(move || async move {
            Html(format!(r#"<!doctype html><title>Frame fixture</title><button id="main-control">Remote control</button>
                <button id="main-action">Remote action</button><button>Not a match</button>
                <button title="Open settings" id="first-setting">First</button>
                <button title="Open settings" id="last-setting">Last</button>
                <button hidden class="visibility" id="hidden-first">Hidden</button>
                <button class="visibility" id="visible-first">Visible</button>
                <button id="yaml-key">Status: ready</button>
                <img id="logo" alt="Project logo">
                <span id="account-label">Account name</span>
                <input id="account" aria-labelledby="account-label" aria-label="Fallback" placeholder="Enter account">
                <a href="/other" id="other-link">Other page</a>
                <iframe id="remote" title="Remote frame" src="http://localhost:{}/frame-child"
                style="position:absolute;left:130px;top:75px;width:320px;height:180px;border:5px solid black"></iframe>"#, address.port()))
        }))
        .route("/frame-child", get(|| async {
            Html(r#"<!doctype html><title>Inner frame</title><body style="margin:0">
                <button style="position:absolute;left:17px;top:23px;width:110px;height:30px"
                onclick="this.dataset.state='clicked in frame'">Remote control</button>
                <script>
                    console.warn('fixture iframe startup');
                    fetch('/fixture-child?source=iframe-startup');
                    window.fixtureWorker = new Worker('/fixture-worker.js');
                    setTimeout(() => new Worker('/fixture-worker.js?delayed'), 300);
                </script>"#)
        }))
        .route("/fixture-worker.js", get(|| async {
            ([("content-type", "text/javascript")], r#"
                const source = location.search ? 'worker-delayed' : 'worker-startup';
                console.warn('fixture ' + source);
                fetch('/fixture-child?source=' + source);
                self.onmessage = async () => {
                    console.warn('fixture dedicated worker');
                    const response = await fetch('/fixture-child?source=worker');
                    self.postMessage(await response.text());
                };
            "#)
        }))
        .route("/fixture-child", get(|| async {
            "fixture child response"
        }))
        .route("/api/parity", post(|body: String| async move {
            ([ ("content-type", "text/plain; charset=utf-8"), ("x-parity", "present") ], format!("real HTTP reply for {body}"))
        }))
        .route("/prompt", get(|| async {
            Html(r#"<!doctype html><meta charset=utf-8><title>Dialog fixture</title>
            <p id="value">waiting</p>
            <script>document.getElementById('value').textContent = 'accepted ' + prompt('Fixture prompt', 'initial');</script>"#)
        }));
    let _server = Server(tokio::spawn(
        async move { axum::serve(listener, router).await },
    ));
    for (host, name) in [(&legacy, "Node"), (&native, "Rust")] {
        eprintln!("Exercising Playwright {name} on Chrome");
        Box::pin(exercise(
            host,
            &format!("http://{address}"),
            workspace.path(),
            name,
        ))
        .await?;
        Box::pin(exercise_frame(host, &format!("http://{address}"), name)).await?;
        Box::pin(exercise_last_tab(host, &format!("http://{address}"), name)).await?;
    }
    Box::pin(legacy_host_code_contract(
        &legacy,
        &format!("http://{address}"),
        workspace.path(),
    ))
    .await?;
    Box::pin(embedded_host_code_contract(
        &legacy,
        &manifest,
        &roots,
        &format!("http://{address}"),
        workspace.path(),
    ))
    .await?;
    Box::pin(exercise_hybrid(
        &root,
        &legacy,
        &format!("http://{address}"),
    ))
    .await?;
    eprintln!(
        "Rust and Playwright 0.0.86 matched 22 schemas and real Chrome cases for browser lifecycle, locators, input, evaluation, file transfer, console and network"
    );
    Ok(())
}

async fn exercise_hybrid(root: &std::path::Path, legacy: &Host, base: &str) -> Result<()> {
    let config: Config = serde_json::from_value(
        json!({"externalMcp":{"enabled":["playwright"],"hybridBrowsers":true}}),
    )?;
    let host = Host::with_root(&config.external_mcp, &[], root);
    let catalogs = host.catalogs().await;
    assert_eq!(catalogs[0].tools.len(), 23);
    assert!(!host.hybrid_linked("playwright").await);
    let unavailable = call(
        &host,
        "browser_run_code_unsafe",
        json!({"code":"async page => page.url()"}),
    )
    .await
    .unwrap_err();
    assert!(format!("{unavailable:#}").contains("No open pages"));
    assert!(!host.hybrid_linked("playwright").await);

    ok(&host, "browser_navigate", json!({"url":base})).await?;
    ok(
        &host,
        "browser_tabs",
        json!({"action":"new","url":format!("{base}/other")}),
    )
    .await?;
    ok(&host, "browser_tabs", json!({"action":"select","index":0})).await?;
    ok(
        &host,
        "browser_evaluate",
        json!({"function":"() => { localStorage.setItem('agentbridge-hybrid', 'from-rust'); }"}),
    )
    .await?;
    assert!(!host.hybrid_linked("playwright").await);
    let source = "async page => page.evaluate(() => { const before = localStorage.getItem('agentbridge-hybrid'); localStorage.setItem('agentbridge-hybrid', 'from-node'); return [before, document.title]; })";
    let first = std::time::Instant::now();
    let result = ok(&host, "browser_run_code_unsafe", json!({"code":source})).await?;
    let cold = first.elapsed();
    assert!(
        result.contains("[\"from-rust\",\"Playwright parity\"]"),
        "{result}"
    );
    assert!(!result.contains("Target.getTargetInfo"), "{result}");
    let state = ok(
        &host,
        "browser_evaluate",
        json!({"function":"() => localStorage.getItem('agentbridge-hybrid')"}),
    )
    .await?;
    assert!(state.contains("\"from-node\""), "{state}");
    assert!(host.hybrid_linked("playwright").await);
    if env::var_os("AGENTBRIDGE_TEST_HYBRID_BENCHMARK").is_some() {
        Box::pin(benchmark(legacy, &host, base)).await?;
    }
    let first = std::time::Instant::now();
    let warm = ok(
        &host,
        "browser_run_code_unsafe",
        json!({"code":"async page => page.title()"}),
    )
    .await?;
    let warm_time = first.elapsed();
    assert!(warm.contains("\"Playwright parity\""), "{warm}");
    let mut script = tempfile::NamedTempFile::new_in(env::current_dir()?)?;
    use std::io::Write as _;
    script.write_all(b"async page => page.title()")?;
    let script = script.into_temp_path();
    let from_file = ok(
        &host,
        "browser_run_code_unsafe",
        json!({"filename":script.to_path_buf(),"code":"async () => 'ignored inline code'"}),
    )
    .await?;
    assert!(
        from_file.contains("\"Playwright parity\"") && !from_file.contains("ignored inline code"),
        "{from_file}"
    );
    let denied = tempfile::NamedTempFile::new()?;
    let reply = call(
        &host,
        "browser_run_code_unsafe",
        json!({"filename":denied.path()}),
    )
    .await?;
    assert_eq!(reply.is_error, Some(true), "{:?}", reply.content);
    let after = ok(
        &host,
        "browser_run_code_unsafe",
        json!({"code":"async page => page.title()"}),
    )
    .await?;
    assert!(after.contains("\"Playwright parity\""), "{after}");
    let first_provider = host
        .provider_process_id("playwright")
        .await
        .context("running upstream PID")?;
    host.disconnect_hybrid_upstream("playwright").await;
    assert!(host.provider_process_id("playwright").await.is_none());
    let still_alive = ok(
        &host,
        "browser_evaluate",
        json!({"function":"() => localStorage.getItem('agentbridge-hybrid')"}),
    )
    .await?;
    assert!(still_alive.contains("\"from-node\""), "{still_alive}");
    let after_restart = ok(&host, "browser_run_code_unsafe", json!({"code":"async page => page.evaluate(() => localStorage.getItem('agentbridge-hybrid'))"})).await?;
    assert!(after_restart.contains("\"from-node\""), "{after_restart}");
    assert_ne!(
        host.provider_process_id("playwright").await,
        Some(first_provider)
    );
    ok(&host, "browser_tabs", json!({"action":"new","url":base})).await?;
    let duplicate = ok(
        &host,
        "browser_run_code_unsafe",
        json!({"code":"async page => page.evaluate(() => { window.selectedDuplicate = true; return window.selectedDuplicate; })"}),
    )
    .await?;
    assert!(duplicate.lines().any(|line| line == "true"), "{duplicate}");
    ok(&host, "browser_tabs", json!({"action":"select","index":0})).await?;
    let original = ok(
        &host,
        "browser_evaluate",
        json!({"function":"() => window.selectedDuplicate === undefined"}),
    )
    .await?;
    assert!(original.lines().any(|line| line == "true"), "{original}");
    ok(&host, "browser_tabs", json!({"action":"select","index":1})).await?;
    ok(
        &host,
        "browser_run_code_unsafe",
        json!({"code":"async page => { await page.close(); }"}),
    )
    .await?;
    let remaining = ok(&host, "browser_tabs", json!({"action":"list"})).await?;
    assert!(
        remaining.contains("- 1: (current) [Playwright parity]"),
        "{remaining}"
    );
    let resumed = ok(
        &host,
        "browser_run_code_unsafe",
        json!({"code":"async page => page.evaluate(() => window.selectedDuplicate)"}),
    )
    .await?;
    assert!(resumed.lines().any(|line| line == "true"), "{resumed}");
    ok(&host, "browser_tabs", json!({"action":"new","url":base})).await?;
    host.close_playwright_before_dispatch();
    let race = call(
        &host,
        "browser_run_code_unsafe",
        json!({"filename":script.to_path_buf()}),
    )
    .await?;
    assert_eq!(race.is_error, Some(true), "{:?}", race.content);
    let after_race = ok(
        &host,
        "browser_run_code_unsafe",
        json!({"code":"async page => page.evaluate(() => window.selectedDuplicate)"}),
    )
    .await?;
    assert!(
        after_race.lines().any(|line| line == "true"),
        "{after_race}"
    );
    ok(&host, "browser_close", json!({})).await?;
    assert!(!host.hybrid_linked("playwright").await);
    ok(&host, "browser_navigate", json!({"url":base})).await?;
    let fresh = ok(&host, "browser_run_code_unsafe", json!({"code":"async page => page.evaluate(() => localStorage.getItem('agentbridge-hybrid') === null)"})).await?;
    assert!(fresh.lines().any(|line| line == "true"), "{fresh}");
    ok(&host, "browser_close", json!({})).await?;
    eprintln!(
        "Hybrid Playwright verified same-tab state, routing errors, lazy startup and cleanup; cold={cold:?}, warm={warm_time:?}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires the pinned Playwright provider and an installed Chrome"]
async fn hybrid_playwright_borrows_rust_contexts_on_real_chrome() -> Result<()> {
    let root = PathBuf::from(
        env::var_os("AGENTBRIDGE_TEST_EXTERNAL_ROOT").context("installed Playwright fixture")?,
    );
    let config: Config = serde_json::from_value(
        json!({"externalMcp":{"enabled":["playwright"],"hybridBrowsers":true}}),
    )?;
    let host = Host::with_root(&config.external_mcp, &[], &root);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/", listener.local_addr()?);
    let _server = Server(tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route(
                "/",
                get(|| async { Html("<!doctype html><title>Hybrid context fixture</title>") }),
            ),
        )
        .await
    }));
    let seed = |name: &str| {
        json!({"function":format!(r#"() => {{
        localStorage.setItem('context', {name});
        sessionStorage.setItem('tab', {name});
        document.cookie = 'context=' + {name} + '; Path=/';
        document.cookie = 'only_' + {name} + '=present; Path=/';
    }}"#, name = json!(name))})
    };
    ok(&host, "browser_navigate", json!({"url":url})).await?;
    ok(&host, "browser_evaluate", seed("default")).await?;
    let default = host.current_hybrid_playwright_target().await?;
    let mut isolated = Vec::new();
    for name in ["amber", "indigo"] {
        let list = ok(
            &host,
            "browser_tabs",
            json!({"action":"new","url":url,"isolatedContext":name}),
        )
        .await?;
        assert!(
            list.lines().any(|line| line.contains("(current)")
                && line.contains(&format!("[isolatedContext: {name}]"))),
            "{list}"
        );
        ok(&host, "browser_evaluate", seed(name)).await?;
        let target = host.current_hybrid_playwright_target().await?;
        assert!(
            target
                .playwright_context
                .as_ref()
                .context("Chrome context")?
                .isolated
        );
        isolated.push(target);
    }
    assert_ne!(isolated[0].target_id, isolated[1].target_id);
    assert_ne!(
        isolated[0].playwright_context.as_ref().unwrap().id,
        isolated[1].playwright_context.as_ref().unwrap().id
    );

    let probe = r#"async page => {
        const context = page.context();
        const cdp = await context.newCDPSession(page);
        const {targetInfo} = await cdp.send('Target.getTargetInfo');
        const browserWide = await cdp.send('Target.getTargets').then(() => true, () => false);
        await cdp.detach();
        const rootCDP = await context.browser().newBrowserCDPSession().then(() => true, () => false);
        const storage = await page.evaluate(() => [localStorage.getItem('context'), sessionStorage.getItem('tab')]);
        return {
            target: targetInfo.targetId, context: targetInfo.browserContextId, storage,
            cookies: Object.fromEntries((await context.cookies(page.url())).map(c => [c.name, c.value])),
            pages: context.pages().length, browserWide, rootCDP
        };
    }"#;
    for index in [2, 1, 0, 2, 1] {
        ok(
            &host,
            "browser_tabs",
            json!({"action":"select","index":index}),
        )
        .await?;
        let (name, expected) = [
            ("default", &default),
            ("amber", &isolated[0]),
            ("indigo", &isolated[1]),
        ][index];
        let reply = ok(&host, "browser_run_code_unsafe", json!({"code":probe})).await?;
        let observed: Value = reply
            .lines()
            .find_map(|line| {
                serde_json::from_str::<Value>(line)
                    .ok()
                    .filter(Value::is_object)
            })
            .with_context(|| format!("Playwright context result: {reply}"))?;
        assert_eq!(
            observed,
            json!({
                "target": expected.target_id, "context": expected.playwright_context.as_ref().unwrap().id,
                "storage": [name, name], "cookies": {"context":name, format!("only_{name}"):"present"},
                "pages":1, "browserWide":false, "rootCDP":false
            }),
            "{reply}"
        );
    }

    let borrowed = ok(&host, "browser_run_code_unsafe", json!({"code":r#"async page => {
        const peer = await page.context().newPage();
        try {
            await peer.goto(page.url());
            return await peer.evaluate(() => [localStorage.getItem('context'), document.cookie, sessionStorage.getItem('tab')]);
        } finally {
            await peer.close();
        }
    }"#})).await?;
    assert!(
        borrowed.lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|value| {
                value[0] == "amber"
                    && value[1].as_str().is_some_and(|cookies| {
                        cookies
                            .split("; ")
                            .any(|cookie| cookie == "only_amber=present")
                    })
                    && value[2].is_null()
            })
        }),
        "{borrowed}"
    );

    // Closing one page may leave the provider with a different current page in
    // the same context. The verified context ID alone must not authorize it.
    ok(
        &host,
        "browser_tabs",
        json!({"action":"new","url":url,"isolatedContext":"amber"}),
    )
    .await?;
    host.close_playwright_before_dispatch();
    let sibling_race = call(
        &host,
        "browser_run_code_unsafe",
        json!({"code":"async page => page.evaluate(() => sessionStorage.setItem('unexpected', 'yes'))"}),
    )
    .await?;
    assert_eq!(
        sibling_race.is_error,
        Some(true),
        "{:?}",
        sibling_race.content
    );
    ok(&host, "browser_tabs", json!({"action":"select","index":1})).await?;
    let unchanged = ok(
        &host,
        "browser_run_code_unsafe",
        json!({"code":"async page => page.evaluate(() => [sessionStorage.getItem('tab'), sessionStorage.getItem('unexpected')])"}),
    )
    .await?;
    assert!(
        unchanged.lines().any(|line| line == r#"["amber",null]"#),
        "{unchanged}"
    );

    host.close_playwright_before_dispatch();
    let closed = call(&host, "browser_run_code_unsafe",
        json!({"code":"async page => page.evaluate(() => localStorage.setItem('unexpected', 'yes'))"})).await?;
    assert_eq!(closed.is_error, Some(true), "{:?}", closed.content);
    let tabs = ok(&host, "browser_tabs", json!({"action":"list"})).await?;
    assert_eq!(
        tabs.lines()
            .filter(|line| line.starts_with("- ") && line.contains("[Hybrid context fixture]"))
            .count(),
        2,
        "{tabs}"
    );
    assert!(!tabs.contains("isolatedContext: amber"), "{tabs}");
    let other = ok(&host, "browser_run_code_unsafe",
        json!({"code":"async page => page.evaluate(() => [localStorage.getItem('context'), localStorage.getItem('unexpected')])"})).await?;
    assert!(
        other.lines().any(|line| line == r#"["indigo",null]"#),
        "{other}"
    );
    ok(
        &host,
        "browser_tabs",
        json!({"action":"new","url":url,"isolatedContext":"amber"}),
    )
    .await?;
    let recreated = host.current_hybrid_playwright_target().await?;
    assert_ne!(recreated.target_id, isolated[0].target_id);
    assert_eq!(
        recreated.playwright_context.as_ref().unwrap().id,
        isolated[0].playwright_context.as_ref().unwrap().id
    );
    let restored = ok(&host, "browser_run_code_unsafe",
        json!({"code":"async page => [await page.evaluate(() => localStorage.getItem('context')), (await page.context().cookies(page.url())).find(cookie => cookie.name === 'context').value]"})).await?;
    assert!(
        restored.lines().any(|line| line == r#"["amber","amber"]"#),
        "{restored}"
    );
    ok(&host, "browser_close", json!({})).await?;
    Ok(())
}

async fn benchmark(legacy: &Host, hybrid: &Host, base: &str) -> Result<()> {
    const REPETITIONS: usize = 12;
    ok(legacy, "browser_navigate", json!({"url":base})).await?;
    let pid_legacy = legacy
        .provider_process_id("playwright")
        .await
        .context("legacy Node PID")?;
    let pid_hybrid = hybrid
        .provider_process_id("playwright")
        .await
        .context("hybrid Node PID")?;
    let pid_rust = std::process::id();
    for (label, host, child) in [
        ("legacy", legacy, pid_legacy),
        ("hybrid", hybrid, pid_hybrid),
    ] {
        let sample = || measure_processes(pid_rust, child);
        let args = json!({"function":"() => document.title"});
        ok(host, "browser_evaluate", args.clone()).await?;
        let before = sample().await?;
        let mut timings = Vec::with_capacity(REPETITIONS);
        for _ in 0..REPETITIONS {
            let start = std::time::Instant::now();
            let result = ok(host, "browser_evaluate", args.clone()).await?;
            timings.push(start.elapsed());
            assert!(result.contains("Playwright parity"));
        }
        let after = sample().await?;
        timings.sort_unstable();
        let median = (timings[REPETITIONS / 2 - 1] + timings[REPETITIONS / 2]) / 2;
        eprintln!(
            "Playwright benchmark {label}: {REPETITIONS} warm browser_evaluate calls; median={median:?}; Node working-set={} bytes, CPU delta={:.2} ms; Rust harness CPU delta={:.2} ms; Chrome excluded",
            after[0].1,
            (after[0].0 - before[0].0) * 1000.0,
            (after[1].0 - before[1].0) * 1000.0
        );
    }
    ok(legacy, "browser_close", json!({})).await?;
    Ok(())
}

async fn measure_processes(rust: u32, node: u32) -> Result<[(f64, u64); 2]> {
    // Use explicit PIDs from the managed processes, never other Node or Chrome instances.
    let command = format!(
        "Get-Process -Id {node},{rust} | Select-Object Id,CPU,WorkingSet64 | ConvertTo-Json -Compress"
    );
    let output = tokio::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &command])
        .creation_flags(0x08000000)
        .output()
        .await?;
    ensure!(output.status.success(), "Get-Process failed");
    let entries: Vec<Value> = serde_json::from_slice(&output.stdout)?;
    let entry = |pid: u32| -> Result<(f64, u64)> {
        let entry = entries
            .iter()
            .find(|entry| entry["Id"] == pid)
            .context("process performance counters")?;
        Ok((
            entry["CPU"].as_f64().context("CPU counter")?,
            entry["WorkingSet64"].as_u64().context("working set")?,
        ))
    };
    Ok([entry(node)?, entry(rust)?])
}

async fn embedded_host_code_contract(
    legacy: &Host,
    manifest: &Value,
    roots: &[crate::files::WorkspaceConfig],
    base: &str,
    workspace: &std::path::Path,
) -> Result<()> {
    let bridge_error = |error: crate::tools::ToolError| anyhow::anyhow!(error.message().to_owned());
    let executable = manifest["Browser"].as_str().map(std::path::Path::new);
    let mut native = Session::launch(executable, roots.to_vec(), &Default::default())
        .await
        .map_err(bridge_error)?;
    let result = async {
        ok(legacy, "browser_navigate", json!({"url":base})).await?;
        let native_page = native.current().await.map_err(bridge_error)?.id;
        native.navigate(native_page, base).await.map_err(bridge_error)?;
        let source = r#"async page => {
            await page.locator('#field').fill('native host typing');
            await page.getByRole('button', {name:'Fixture click', exact:true}).click();
            const value = await page.locator('#field').evaluate((el, suffix) => el.value + suffix, '!');
            const title = await page.evaluate(extra => document.title + extra, '?');
            const url = page.url();
            const response = await page.goto(url + 'other');
            return {title, value, url, hostDocument: typeof document,
                    status: response.status(), ok: response.ok(), responseUrl: response.url()};
        }"#;
        let filename = workspace.join("host-code-native.js");
        fs::write(&filename, source)?;
        let input = json!({"filename":filename,"code":"async () => 'ignored'"});
        let reference = ok(legacy, "browser_run_code_unsafe", input.clone()).await?;
        let reference = reference.lines().find(|line| line.starts_with("{\"title\"")).context("provider host JSON")?;
        let output = serde_json::from_value::<host_code::Args>(input)?.execute(&mut native).await
            .map_err(bridge_error)?.context("embedded host JSON")?;
        assert_eq!(serde_json::from_str::<Value>(&output)?, serde_json::from_str::<Value>(reference)?);
        assert!(output.contains("native host typing!"));

        let outside = tempfile::NamedTempFile::new()?;
        assert!(serde_json::from_value::<host_code::Args>(json!({"filename":outside.path()}))?
            .execute(&mut native).await.is_err());
        for source in [
            "async page => { await page.goto('file:///C:/agentbridge-not-a-fixture'); }",
            "async () => { throw new Error('host fixture failure'); }",
            "async () => { await new Promise(() => {}); }"
        ] {
            assert!(serde_json::from_value::<host_code::Args>(json!({"code":source}))?
                .execute(&mut native).await.is_err(), "{source}");
        }
        let globals = serde_json::from_value::<host_code::Args>(json!({
            "code":"async () => [typeof require, typeof process, typeof fetch, typeof __hostCall]"
        }))?.execute(&mut native).await.map_err(bridge_error)?;
        assert_eq!(globals.as_deref(), Some("[\"undefined\",\"undefined\",\"undefined\",\"undefined\"]"));
        ok(legacy, "browser_close", json!({})).await?;
        eprintln!("Embedded QuickJS matched 0.0.86 on real Page and Locator calls, file precedence, and result JSON; workspace and file URL denials verified");
        Ok(())
    }.await;
    native.close().await;
    result
}

async fn legacy_host_code_contract(
    host: &Host,
    base: &str,
    workspace: &std::path::Path,
) -> Result<()> {
    let source = "async page => ({ title: await page.title(), hostDocument: typeof document, pageDocument: await page.evaluate(() => typeof document) })";
    let filename = workspace.join("host-code-fixture.js");
    fs::write(&filename, source)?;
    ok(host, "browser_navigate", json!({"url":base})).await?;
    let result = ok(
        host,
        "browser_run_code_unsafe",
        json!({"filename":filename,"code":"async () => 'ignored inline code'"}),
    )
    .await?;
    let output = result
        .lines()
        .find(|line| line.starts_with("{\"title\""))
        .context("host code JSON result")?;
    assert_eq!(
        serde_json::from_str::<Value>(output)?,
        json!({"title":"Playwright parity","hostDocument":"undefined","pageDocument":"object"})
    );
    let code = tempfile::NamedTempFile::new()?;
    let outside = call(
        host,
        "browser_run_code_unsafe",
        json!({"filename":code.path()}),
    )
    .await?;
    assert_eq!(outside.is_error, Some(true), "{:?}", outside.content);
    ok(host, "browser_close", json!({})).await?;
    Ok(())
}

async fn exercise_frame(host: &Host, base: &str, label: &str) -> Result<()> {
    ok(
        host,
        "browser_navigate",
        json!({"url":format!("{base}/frames")}),
    )
    .await?;
    let viewport = ok(
        host,
        "browser_evaluate",
        json!({"function":"() => [innerWidth, innerHeight]"}),
    )
    .await?;
    assert!(
        viewport.contains("960") && viewport.contains("700"),
        "{label}: {viewport}"
    );
    for (suffix, expected) in [
        (".nth(1)", "main-action"),
        (".first()", "main-control"),
        (".last()", "main-action"),
    ] {
        let target =
            format!("getByRole('button', {{ name: /^remote (control|action)$/i }}){suffix}");
        let selected = ok(
            host,
            "browser_evaluate",
            json!({"target":target,"function":"element => element.id"}),
        )
        .await?;
        assert!(
            selected.contains(&format!("\"{expected}\"")),
            "{label}: {selected}"
        );
    }
    for (target, expected) in [
        ("getByTitle('Open settings').last()", "last-setting"),
        ("getByTitle(/^open settings$/i).first()", "first-setting"),
        (
            "locator('.visibility').filter({ visible: true }).first()",
            "visible-first",
        ),
        ("locator('body >> button[title]').last()", "last-setting"),
        (
            "locator('#last-setting').or(locator('#first-setting')).first()",
            "first-setting",
        ),
        (
            "locator('button').and(locator('#first-setting'))",
            "first-setting",
        ),
        ("getByAltText('Project logo', { exact: true })", "logo"),
        ("getByLabel('Account name', { exact: true })", "account"),
        ("locator('button[title]').nth(-2)", "first-setting"),
        ("text=\"Other page\"", "other-link"),
        (
            "locator('body').locator('button[title]').filter({ hasText: /^Last$/ }).first()",
            "last-setting",
        ),
        ("css=body >> css=button[title] >> nth=0", "first-setting"),
        (
            "locator('body').getByRole('button', { name: 'Remote action', exact: true }).first()",
            "main-action",
        ),
    ] {
        let result = ok(
            host,
            "browser_evaluate",
            json!({"target":target,"function":"element => element.id"}),
        )
        .await?;
        assert!(
            result.contains(&format!("\"{expected}\"")),
            "{label}: {target}: {result}"
        );
    }
    let full = ok(host, "browser_snapshot", json!({})).await?;
    let button_ref = full
        .lines()
        .find(|line| line.contains("button \"Remote action\""))
        .and_then(|line| line.split_once("[ref="))
        .and_then(|(_, tail)| tail.split_once(']'))
        .context("main action snapshot reference")?
        .0;
    let link = ok(host, "browser_snapshot", json!({"target":"#other-link"})).await?;
    assert!(link.contains("- /url: /other"), "{label}: {link}");
    let input = ok(
        host,
        "browser_snapshot",
        json!({"target":"#account","depth":0}),
    )
    .await?;
    assert!(
        input.contains("- /placeholder: Enter account"),
        "{label}: {input}"
    );
    let quoted = ok(host, "browser_snapshot", json!({"target":"#yaml-key"})).await?;
    assert!(
        quoted
            .lines()
            .any(|line| line.starts_with("- 'button \"Status: ready\"") && line.ends_with('\'')),
        "{label}: {quoted}"
    );
    let previous = call(
        host,
        "browser_snapshot",
        json!({"target":button_ref,"boxes":true,"depth":0}),
    )
    .await?;
    assert_eq!(
        previous.is_error,
        Some(true),
        "{label}: {:?}",
        previous.content
    );
    let refreshed = ok(host, "browser_snapshot", json!({})).await?;
    assert!(
        refreshed
            .lines()
            .any(|line| line.contains("button \"Remote action\"")
                && line.contains(&format!("[ref={button_ref}]"))),
        "{label}: {refreshed}"
    );
    let current = ok(
        host,
        "browser_snapshot",
        json!({"target":button_ref,"boxes":true,"depth":0}),
    )
    .await?;
    assert!(
        current.contains("Remote action")
            && current.contains("[box=")
            && !current.contains("Other page"),
        "{label}: {current}"
    );
    let target =
        "frameLocator('#remote').getByRole('button', { name: 'Remote control', exact: true })";
    let snapshot = ok(
        host,
        "browser_snapshot",
        json!({"target":target,"boxes":true}),
    )
    .await?;
    let node = snapshot
        .lines()
        .find(|line| line.contains("button \"Remote control\""))
        .context("cross-origin snapshot node")?;
    eprintln!("{label} cross-origin frame snapshot: {node}");
    assert!(node.contains("[box=17,23,110,30]"), "{label}: {snapshot}");
    let reference = node
        .split_once("[ref=")
        .and_then(|(_, tail)| tail.split_once(']'))
        .context("cross-origin ref")?
        .0;
    assert!(reference.starts_with('f'), "{label}: {node}");
    let frame_url = ok(
        host,
        "browser_evaluate",
        json!({"target":reference,"function":"element => element.ownerDocument.URL"}),
    )
    .await?;
    assert!(
        frame_url.contains("localhost") && frame_url.contains("/frame-child"),
        "{label}: {frame_url}"
    );
    ok(host, "browser_click", json!({"target":target})).await?;
    let state = ok(host, "browser_evaluate", json!({"target":"frameLocator('#remote').locator('button')","function":"element => [element.dataset.state, window.location.hostname]"})).await?;
    assert!(
        state.contains("clicked in frame") && state.contains("localhost"),
        "{label}: {state}"
    );
    let child = ok(
        host,
        "browser_evaluate",
        json!({
            "target":"frameLocator('#remote').locator('button')",
            "function":r#"async () => {
            console.warn('fixture remote iframe');
            await (await fetch('/fixture-child?source=iframe')).text();
            return await new Promise(resolve => {
                window.fixtureWorker.onmessage = message => resolve(message.data);
                window.fixtureWorker.postMessage('fixture');
            });
        }"#
        }),
    )
    .await?;
    assert!(child.contains("fixture child response"), "{label}: {child}");
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let console = ok(host, "browser_console_messages", json!({"level":"warning"})).await?;
    for marker in [
        "fixture remote iframe",
        "fixture dedicated worker",
        "fixture iframe startup",
        "fixture worker-startup",
        "fixture worker-delayed",
    ] {
        assert_eq!(console.matches(marker).count(), 1, "{label}: {console}");
    }
    let requests = ok(
        host,
        "browser_network_requests",
        json!({"filter":"fixture-child"}),
    )
    .await?;
    for source in [
        "iframe",
        "worker",
        "iframe-startup",
        "worker-startup",
        "worker-delayed",
    ] {
        assert_eq!(
            requests.matches(&format!("source={source} =>")).count(),
            1,
            "{label}: {requests}"
        );
        let index: u64 = requests
            .lines()
            .find(|line| line.contains(&format!("source={source} => [200]")))
            .and_then(|line| line.split_once('.'))
            .with_context(|| format!("{label}: missing {source} request in {requests}"))?
            .0
            .parse()?;
        let body = ok(
            host,
            "browser_network_request",
            json!({"index":index,"part":"response-body"}),
        )
        .await?;
        assert!(body.contains("fixture child response"), "{label}: {body}");
    }
    let frame_document = ok(
        host,
        "browser_network_requests",
        json!({"filter":"frame-child$","static":true}),
    )
    .await?;
    assert_eq!(
        frame_document.matches("/frame-child => [200]").count(),
        1,
        "{label}: {frame_document}"
    );
    ok(host, "browser_close", json!({})).await?;
    Ok(())
}

async fn exercise_last_tab(host: &Host, base: &str, label: &str) -> Result<()> {
    ok(host, "browser_navigate", json!({"url":base})).await?;
    ok(
        host,
        "browser_evaluate",
        json!({"function":"() => localStorage.setItem('survives-tab-close', 'yes')"}),
    )
    .await?;
    let closed = ok(host, "browser_tabs", json!({"action":"close"})).await?;
    assert!(closed.contains("No open tabs"), "{label}: {closed}");
    ok(host, "browser_navigate", json!({"url":base})).await?;
    let state = ok(
        host,
        "browser_evaluate",
        json!({"function":"() => localStorage.getItem('survives-tab-close')"}),
    )
    .await?;
    assert!(
        state.lines().any(|line| line == "\"yes\""),
        "{label}: {state}"
    );
    let opened = ok(
        host,
        "browser_tabs",
        json!({"action":"new","url":"","isolatedContext":""}),
    )
    .await?;
    assert!(
        opened.contains("(current)") && !opened.contains("isolatedContext"),
        "{label}: {opened}"
    );
    ok(
        host,
        "browser_tabs",
        json!({"action":"new","url":base,"isolatedContext":"parity"}),
    )
    .await?;
    let isolated = ok(
        host,
        "browser_evaluate",
        json!({"function":"() => localStorage.getItem('survives-tab-close')"}),
    )
    .await?;
    assert!(
        isolated.lines().any(|line| line == "null"),
        "{label}: {isolated}"
    );
    ok(
        host,
        "browser_evaluate",
        json!({"function":"() => localStorage.setItem('isolated-value','same-context')"}),
    )
    .await?;
    ok(host, "browser_tabs", json!({"action":"close"})).await?;
    ok(
        host,
        "browser_tabs",
        json!({"action":"new","url":base,"isolatedContext":"parity"}),
    )
    .await?;
    let reused = ok(
        host,
        "browser_evaluate",
        json!({"function":"() => localStorage.getItem('isolated-value')"}),
    )
    .await?;
    assert!(
        reused.lines().any(|line| line == "\"same-context\""),
        "{label}: {reused}"
    );
    ok(host, "browser_close", json!({})).await?;
    ok(host, "browser_navigate", json!({"url":base})).await?;
    let persisted = ok(
        host,
        "browser_evaluate",
        json!({"function":"() => localStorage.getItem('survives-tab-close')"}),
    )
    .await?;
    assert!(
        persisted.lines().any(|line| line == "\"yes\""),
        "{label}: {persisted}"
    );
    ok(host, "browser_close", json!({})).await?;
    Ok(())
}

async fn exercise(host: &Host, base: &str, workspace: &std::path::Path, label: &str) -> Result<()> {
    let blank = ok(host, "browser_tabs", json!({"action":"list"})).await?;
    assert!(
        blank.contains("- 0: (current)") && blank.contains("about:blank"),
        "{label}: {blank}"
    );
    let home = ok(
        host,
        "browser_navigate",
        json!({"url":base.strip_prefix("http://").unwrap()}),
    )
    .await?;
    assert!(
        home.contains("Page URL:") && home.contains("Playwright parity"),
        "{label}: {home}"
    );
    ok(host, "browser_click", json!({"target":"getByRole('button', { name: 'Fixture click' })", "doubleClick":true,"modifiers":["Shift"]})).await?;
    ok(
        host,
        "browser_wait_for",
        json!({"text":"double true","time":2}),
    )
    .await?;
    ok(host, "browser_click", json!({"target":"getByTestId('click-button')","button":"right","modifiers":["ControlOrMeta"]})).await?;
    ok(
        host,
        "browser_wait_for",
        json!({"text":"right true","time":2}),
    )
    .await?;
    ok(
        host,
        "browser_drag",
        json!({"startTarget":"#source","endTarget":"getByText('Drop fixture', { exact: true })"}),
    )
    .await?;
    ok(
        host,
        "browser_wait_for",
        json!({"text":"drag result","time":2}),
    )
    .await?;
    ok(host, "browser_fill_form", json!({"fields":[
        {"target":"getByLabel('Fixture checkbox')","name":"Check","type":"checkbox","value":"true"},
        {"target":"#radio","name":"Radio","type":"radio","value":"true"},
        {"target":"#slider","name":"Slider","type":"slider","value":"72"},
        {"target":"#choices","name":"Choice","type":"combobox","value":"Full plan"},
        {"target":"getByRole('textbox', { name: 'Fixture field', exact: true })","name":"Text","type":"textbox","value":"form value"}
    ]})).await?;
    let value = ok(host, "browser_evaluate", json!({"target":"#field","function":"async el => ({value: el.value, browser: window.fixtureValue, check: document.querySelector('#check').checked, radio: document.querySelector('#radio').checked, slider: document.querySelector('#slider').value, selection: document.querySelector('#choices').value})"})).await?;
    for expected in [
        "form value",
        "real browser state",
        "\"check\": true",
        "\"radio\": true",
        "\"slider\": \"72\"",
        "\"selection\": \"full\"",
    ] {
        assert!(value.contains(expected), "{label}: {value}");
    }
    let report = workspace.join(format!("evaluation-{label}"));
    ok(
        host,
        "browser_evaluate",
        json!({"function":"document.title","filename":report}),
    )
    .await?;
    assert_eq!(
        fs::read_to_string(report)?,
        "\"Playwright parity\"",
        "{label}"
    );
    Box::pin(exercise_transfers(host, workspace, label)).await?;
    Box::pin(exercise_diagnostics(host, base, label)).await?;
    let snapshot = ok(host, "browser_snapshot", json!({})).await?;
    assert!(
        snapshot.contains("heading \"Playwright fixture\"")
            && snapshot.contains("textbox \"Fixture field\""),
        "{label}: {snapshot}"
    );
    let scoped = ok(
        host,
        "browser_snapshot",
        json!({"target":"h1","boxes":true,"depth":1}),
    )
    .await?;
    assert!(
        scoped.contains("Playwright fixture")
            && scoped.contains("[box=")
            && !scoped.contains("Fixture field"),
        "{label}: {scoped}"
    );
    let snapshot_file = workspace.join(format!("scoped-snapshot-{label}"));
    let filename = if label == "Rust" {
        std::path::Path::new("scoped-snapshot-Rust")
    } else {
        &snapshot_file
    };
    ok(
        host,
        "browser_snapshot",
        json!({"target":"getByRole('heading', {name: 'Playwright fixture'})","filename":filename}),
    )
    .await?;
    assert!(fs::read_to_string(snapshot_file)?.contains("heading \"Playwright fixture\""));
    if label == "Rust" {
        let denied = call(
            host,
            "browser_snapshot",
            json!({"filename":"../outside-workspace.yml"}),
        )
        .await?;
        assert_eq!(denied.is_error, Some(true), "{:?}", denied.content);
    }
    let snapshot = ok(host, "browser_snapshot", json!({})).await?;
    let field_ref = snapshot
        .lines()
        .find(|line| line.contains("textbox \"Fixture field\""))
        .and_then(|line| line.split_once("[ref="))
        .and_then(|(_, end)| end.split_once(']'))
        .context("editable element reference")?
        .0;
    ok(
        host,
        "browser_type",
        json!({"target":field_ref,"text":"abc"}),
    )
    .await?;
    ok(
        host,
        "browser_wait_for",
        json!({"text":"typed abc keys 0","time":2}),
    )
    .await?;
    ok(
        host,
        "browser_type",
        json!({"target":"#field","text":"x","slowly":true}),
    )
    .await?;
    ok(
        host,
        "browser_wait_for",
        json!({"text":"typed abcx keys 1","time":2}),
    )
    .await?;
    ok(host, "browser_press_key", json!({"key":"Backspace"})).await?;
    ok(
        host,
        "browser_wait_for",
        json!({"text":"typed abc keys 2","time":2}),
    )
    .await?;
    ok(host, "browser_hover", json!({"target":"#hover"})).await?;
    ok(
        host,
        "browser_wait_for",
        json!({"text":"hover observed","time":2}),
    )
    .await?;
    ok(
        host,
        "browser_select_option",
        json!({"target":"#choices","values":["Full plan","basic"]}),
    )
    .await?;
    ok(
        host,
        "browser_wait_for",
        json!({"text":"selected basic and full","time":2}),
    )
    .await?;
    let waited = ok(
        host,
        "browser_wait_for",
        json!({"text":"ready marker","time":3}),
    )
    .await?;
    assert!(
        waited.contains("Waited for ready marker"),
        "{label}: {waited}"
    );
    let hidden = ok(
        host,
        "browser_wait_for",
        json!({"textGone":"pending marker","time":2}),
    )
    .await?;
    assert!(
        hidden.contains("Waited for pending marker"),
        "{label}: {hidden}"
    );
    ok(host, "browser_resize", json!({"width":620,"height":440})).await?;
    let resized = ok(
        host,
        "browser_wait_for",
        json!({"text":"viewport 620 by 440","time":3}),
    )
    .await?;
    assert!(
        resized.contains("Waited for viewport 620 by 440"),
        "{label}: {resized}"
    );
    let screenshot = call(host, "browser_take_screenshot", json!({"scale":"css"})).await?;
    ensure!(
        screenshot.is_error != Some(true),
        "{label}: {:?}",
        screenshot.content
    );
    let image = screenshot
        .content
        .iter()
        .find_map(|part| part.as_image())
        .context("inline PNG screenshot")?;
    let decoded = STANDARD.decode(&image.data)?;
    let reader = png::Decoder::new(std::io::Cursor::new(decoded)).read_info()?;
    assert_eq!(
        (reader.info().width, reader.info().height),
        (620, 440),
        "{label}"
    );
    let element = call(
        host,
        "browser_take_screenshot",
        json!({
            "target":"#field", "element":"fixture field","filename":workspace.join(format!("fixture-{label}.jpeg")),"scale":"device"
        }),
    )
    .await?;
    ensure!(
        element.is_error != Some(true),
        "{label}: {:?}",
        element.content
    );
    assert!(element.content.iter().all(|part| part.as_image().is_none()));
    let denied_capture = call(
        host,
        "browser_take_screenshot",
        json!({
            "target":"#field","fullPage":true,"scale":"css"
        }),
    )
    .await?;
    assert_eq!(
        denied_capture.is_error,
        Some(true),
        "{label}: {:?}",
        denied_capture.content
    );
    ok(
        host,
        "browser_navigate",
        json!({"url":format!("{base}/other")}),
    )
    .await?;
    let back = ok(host, "browser_navigate_back", json!({})).await?;
    assert!(back.contains("Playwright parity"), "{label}: {back}");
    Box::pin(exercise_contexts(host, base, label)).await?;
    let denied = call(
        host,
        "browser_navigate",
        json!({"url":"file:///C:/agentbridge-test-forbidden.txt"}),
    )
    .await?;
    assert_eq!(denied.is_error, Some(true), "{label}: {:?}", denied.content);
    let prompt = ok(
        host,
        "browser_navigate",
        json!({"url":format!("{base}/prompt")}),
    )
    .await?;
    assert!(
        prompt.contains("Modal state") && prompt.contains("prompt"),
        "{label}: {prompt}"
    );
    ok(
        host,
        "browser_handle_dialog",
        json!({"accept":true,"promptText":"hello fixture"}),
    )
    .await?;
    let value = ok(
        host,
        "browser_wait_for",
        json!({"text":"accepted hello fixture","time":3}),
    )
    .await?;
    assert!(
        value.contains("Waited for accepted hello fixture"),
        "{label}: {value}"
    );
    let closed = ok(host, "browser_close", json!({})).await?;
    assert!(closed.contains("No open tabs"), "{label}: {closed}");
    Ok(())
}

async fn exercise_contexts(host: &Host, base: &str, label: &str) -> Result<()> {
    ok(host, "browser_evaluate", json!({"function":"() => {document.cookie = 'agentbridge_fixture=default_context; path=/';}"})).await?;
    let new = ok(
        host,
        "browser_tabs",
        json!({"action":"new","url":format!("{base}/other"),"isolatedContext":"fixture"}),
    )
    .await?;
    assert!(
        new.contains("- 1: (current)") && new.contains("isolatedContext: fixture"),
        "{label}: {new}"
    );
    let cookies = ok(
        host,
        "browser_evaluate",
        json!({"function":"document.cookie"}),
    )
    .await?;
    assert!(!cookies.contains("default_context"), "{label}: {cookies}");
    ok(host, "browser_evaluate", json!({"function":"() => {document.cookie = 'agentbridge_fixture=second_context; path=/';}"})).await?;
    ok(
        host,
        "browser_tabs",
        json!({"action":"new","url":base,"isolatedContext":"fixture"}),
    )
    .await?;
    let cookies = ok(
        host,
        "browser_evaluate",
        json!({"function":"document.cookie"}),
    )
    .await?;
    assert!(
        cookies.contains("agentbridge_fixture=second_context"),
        "{label}: {cookies}"
    );
    ok(host, "browser_tabs", json!({"action":"close","index":2})).await?;
    let selected = ok(host, "browser_tabs", json!({"action":"select","index":0})).await?;
    assert!(selected.contains("- 0: (current)"), "{label}: {selected}");
    let cookies = ok(
        host,
        "browser_evaluate",
        json!({"function":"document.cookie"}),
    )
    .await?;
    assert!(
        cookies.contains("agentbridge_fixture=default_context"),
        "{label}: {cookies}"
    );
    let closed = ok(host, "browser_tabs", json!({"action":"close","index":1})).await?;
    assert!(!closed.contains("- 1:"), "{label}: {closed}");
    Ok(())
}

async fn call(host: &Host, tool: &str, args: Value) -> Result<rmcp::model::CallToolResult> {
    let params = rmcp::model::CallToolRequestParams::new(format!("playwright.{tool}"))
        .with_arguments(args.as_object().context("Playwright args")?.clone());
    let response = Box::pin(host.call(params))
        .await
        .context("provider tool call")?;
    match response {
        rmcp::model::CallToolResponse::Complete(result) => Ok(result),
        _ => anyhow::bail!("unexpected Playwright tool continuation"),
    }
}

async fn exercise_transfers(host: &Host, workspace: &std::path::Path, label: &str) -> Result<()> {
    let file = workspace.join("payload.txt");
    fs::write(&file, "fixture file bytes")?;
    let no_picker = call(host, "browser_file_upload", json!({"paths":[file]})).await?;
    assert_eq!(
        no_picker.is_error,
        Some(true),
        "{label}: {:?}",
        no_picker.content
    );

    let picker = ok(host, "browser_click", json!({"target":"#choose"})).await?;
    assert!(picker.contains("browser_file_upload"), "{label}: {picker}");
    if label == "Rust" {
        let outside = tempfile::NamedTempFile::new()?;
        let denied = call(
            host,
            "browser_file_upload",
            json!({"paths":[outside.path()]}),
        )
        .await?;
        assert_eq!(denied.is_error, Some(true), "{label}: {:?}", denied.content);
    }
    ok(host, "browser_file_upload", json!({"paths":[file]})).await?;
    ok(
        host,
        "browser_wait_for",
        json!({"text":"uploaded payload.txt: fixture file bytes", "time":2}),
    )
    .await?;
    ok(host, "browser_click", json!({"target":"#choose"})).await?;
    ok(host, "browser_file_upload", json!({})).await?;
    let retained = ok(
        host,
        "browser_evaluate",
        json!({"function":"document.querySelector('#upload').files[0].name"}),
    )
    .await?;
    assert!(retained.contains("payload.txt"), "{label}: {retained}");

    ok(
        host,
        "browser_drop",
        json!({"target":"#drop-zone","paths":[file],"data":{"text/plain":"actual MIME payload"}}),
    )
    .await?;
    ok(host, "browser_wait_for", json!({"text":"actual MIME payload dropped payload.txt text/plain: fixture file bytes", "time":2})).await?;
    let rejected = call(
        host,
        "browser_drop",
        json!({"target":"h1", "data":{"text/plain":"declined"}}),
    )
    .await?;
    assert_eq!(
        rejected.is_error,
        Some(true),
        "{label}: {:?}",
        rejected.content
    );
    Ok(())
}

async fn exercise_diagnostics(host: &Host, base: &str, label: &str) -> Result<()> {
    let evaluated = ok(host, "browser_evaluate", json!({"function": "async () => { console.debug('fixture debugging'); console.warn('fixture warning'); console.error('fixture error'); const response = await fetch('/api/parity', {method:'POST', headers:{'x-fixture':'present'}, body:'actual request body'}); return await response.text(); }"})).await?;
    assert!(
        evaluated.contains("real HTTP reply for actual request body"),
        "{label}: {evaluated}"
    );
    let warning = ok(host, "browser_console_messages", json!({"level":"warning"})).await?;
    assert!(
        warning.contains("[WARNING] fixture warning")
            && warning.contains("[ERROR] fixture error")
            && !warning.contains("fixture debugging"),
        "{label}: {warning}"
    );
    let debug = ok(host, "browser_console_messages", json!({"level":"debug"})).await?;
    assert!(
        debug.contains("[DEBUG] fixture debugging"),
        "{label}: {debug}"
    );
    let requests = ok(
        host,
        "browser_network_requests",
        json!({"filter":"/api/parity$"}),
    )
    .await?;
    let index: u64 = requests
        .lines()
        .find(|line| line.contains("[POST]") && line.contains("/api/parity => [200]"))
        .and_then(|line| line.split_once('.'))
        .with_context(|| format!("{label}: expected a numbered network entry in {requests}"))?
        .0
        .parse()?;
    let request = ok(host, "browser_network_request", json!({"index":index})).await?;
    assert!(
        request.contains("x-fixture: present") && request.contains("x-parity: present"),
        "{label}: {request}"
    );
    for (part, expected) in [
        ("request-body", "actual request body"),
        ("response-body", "real HTTP reply for actual request body"),
    ] {
        let result = ok(
            host,
            "browser_network_request",
            json!({"index":index,"part":part}),
        )
        .await?;
        assert!(result.contains(expected), "{label}: {result}");
    }
    ok(
        host,
        "browser_navigate",
        json!({"url":format!("{base}/other")}),
    )
    .await?;
    let since = ok(host, "browser_console_messages", json!({})).await?;
    let all = ok(host, "browser_console_messages", json!({"all":true})).await?;
    assert!(
        since.contains("other-page-info")
            && !since.contains("fixture warning")
            && all.contains("fixture warning"),
        "{label}: {since}\n{all}"
    );
    let since = ok(
        host,
        "browser_network_requests",
        json!({"filter":"/api/parity$"}),
    )
    .await?;
    let all = ok(
        host,
        "browser_network_requests",
        json!({"filter":"/api/parity$","all":true}),
    )
    .await?;
    assert!(
        !since.contains("[POST]") && all.contains("[POST]"),
        "{label}: {since}\n{all}"
    );
    ok(host, "browser_navigate", json!({"url":base})).await?;
    Ok(())
}

async fn ok(host: &Host, tool: &str, args: Value) -> Result<String> {
    let result = call(host, tool, args).await?;
    let text = result
        .content
        .iter()
        .filter_map(|content| content.as_text())
        .map(|content| content.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    ensure!(result.is_error != Some(true), "{tool}: {text}");
    Ok(text)
}

struct Server(tokio::task::JoinHandle<std::io::Result<()>>);
impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}
