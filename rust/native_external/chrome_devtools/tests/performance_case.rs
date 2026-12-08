use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{Router, response::Html, routing::get};
use base64::{Engine, engine::general_purpose::STANDARD};
use rmcp::model::CallToolResult;
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    process::Command,
    time::{sleep, timeout},
};

use super::{Host, call_chrome};

const EXTENDED_INSIGHTS: &[&str] = &[
    "Cache",
    "DOMSize",
    "DuplicatedJavaScript",
    "FontDisplay",
    "ForcedReflow",
    "ImageDelivery",
    "LegacyJavaScript",
    "ModernHTTP",
    "NetworkDependencyTree",
    "SlowCSSSelector",
    "ThirdParties",
    "RenderBlocking",
];

pub(super) async fn run(host: &Host, other_page: &Value, test_positive: bool) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let base = format!("http://insight.agentbridge.test:{port}");
    let url = format!("{base}/performance");
    let image = hero_png()?;
    let font = fs::read(
        PathBuf::from(env::var_os("WINDIR").context("Windows font directory")?)
            .join("Fonts/arial.ttf"),
    )?;
    let router = Router::new().route(
        "/performance",
        get(move || async move {
            Html(
                r#"<!doctype html><meta charset="utf-8">
        <meta name="viewport" content="width=device-width, initial-scale=1">
        <title>Local trace parity</title>
        <link rel="stylesheet" href="/render-blocking.css">
        <link rel="stylesheet" href="/fixture.css?1"><link rel="stylesheet" href="/fixture.css?2">
        <link rel="stylesheet" href="/fixture.css?3"><link rel="stylesheet" href="/fixture.css?4">
        <style>body { margin: 0; font-family: Arial } h1 { font-size: 45px }</style>
        <div id="shift"></div><h1>Largest contentful paint in the local fixture</h1>
        <button id="press">Measure an interaction</button>
        <div id="grid"></div>
        <img src="/hero.png" width="32" height="24">
        <small class="fixture-font">Web font fixture</small>
        <script defer src="http://script.agentbridge-fixture.test:FIXTURE_PORT/third-party.js"></script>
        <script>
          const grid = document.getElementById('grid');
          grid.style.cssText = 'position:absolute;left:-4000px;width:300px';
          grid.innerHTML = '<span class="cell"><b>fixture</b></span>'.repeat(2200);
          setTimeout(() => { shift.style.height = '160px'; }, 350);
          press.addEventListener('click', () => {
            for (let i = 0; i < 16; ++i) {
              grid.style.width = (310 + i) + 'px';
              void grid.offsetHeight;
            }
            const started = performance.now();
            while (performance.now() - started < 105) {}
            press.style.backgroundColor = '#369';
          });
        </script>"#.replace("FIXTURE_PORT", &port.to_string()),
            )
        }),
    ).route("/render-blocking.css", get(|| async {
        sleep(Duration::from_millis(230)).await;
        let stylesheet = format!("@import url('/dependency.css'); #grid > :nth-child(2n) b {{ color: #123 }}\n/*{}*/", "render blocking fixture ".repeat(36_000));
        ([("content-type", "text/css"), ("cache-control", "max-age=60")], stylesheet)
    })).route("/dependency.css", get(|| async {
        ([("content-type", "text/css"), ("cache-control", "max-age=60")],
         "#grid .cell:has(b) { font-weight: bold; }")
    })).route("/fixture.css", get(|| async {
        ([("content-type", "text/css"), ("cache-control", "max-age=60")],
         "@font-face {font-family: fixture-web; src: url('/fixture.ttf'); font-display: block} .fixture-font {font-family: fixture-web, sans-serif}")
    })).route("/fixture.ttf", get(move || {
        let font = font.clone();
        async move {
            sleep(Duration::from_millis(150)).await;
            ([("content-type", "font/ttf"), ("cache-control", "max-age=60")], font)
        }
    })).route("/third-party.js", get(|| async {
        ([("content-type", "text/javascript"), ("cache-control", "max-age=60")],
         "document.documentElement.dataset.fixtureThirdParty = 'loaded';")
    })).route("/positive-insights", get(move || async move {
        Html(format!(r#"<!doctype html><meta charset="utf-8">
            <link rel="stylesheet" href="http://script.agentbridge-fixture.test:{port}/positive-blocking.css">
            <script defer src="/positive-bundle-a.js"></script>
            <script defer src="/positive-bundle-b.js"></script>
            <title>Positive insight fixture</title><h1>Heading</h1><div id="grid"></div>
            <script>
                const grid = document.getElementById('grid');
                grid.innerHTML = '<div class="row"><span>Layout fixture</span></div>'.repeat(12000);
                setTimeout(() => {{
                    grid.classList.add('changed');
                    void grid.offsetHeight;
                }}, 250);
            </script>"#))
    })).route("/positive-blocking.css", get(|| async {
        sleep(Duration::from_millis(300)).await;
        let css = ".row span { display:block } .changed .row span { font-size:19px }";
        ([("content-type", "text/css"), ("cache-control", "no-store"), ("access-control-allow-origin", "*")],
         format!("{css} /* {} */", "blocking stylesheet content ".repeat(7000)))
    })).route("/positive-bundle-a.js", get(|| async { bundle("a") }))
    .route("/positive-bundle-b.js", get(|| async { bundle("b") }))
    .route("/hero-eager", get(|| async {
        Html(r#"<!doctype html><title>Early image</title><img src="/hero.png" width="640" height="480" fetchpriority="high">"#)
    })).route("/hero-late", get(|| async {
        Html(r#"<!doctype html><title>Late image</title><script>
            addEventListener('load', () => setTimeout(() => {
                const img = document.createElement('img');
                img.width = 640; img.height = 480; img.loading = 'lazy';
                img.src = '/hero.png'; document.body.append(img);
            }, 120));
        </script>"#)
    })).route("/hero.png", get(move || async move {
        ([("content-type", "image/png"), ("cache-control", "no-store")], image)
    }));
    let _server = Server(tokio::spawn(
        async move { axum::serve(listener, router).await },
    ));
    if test_positive {
        let workspace = tempfile::tempdir()?;
        return positive_insights(host, &format!("{base}/positive-insights"), workspace.path())
            .await;
    }
    let open = invoke(host, "new_page", json!({"url":url})).await?;
    let page_id = structured(&open)?["pages"]
        .as_array()
        .context("page list")?
        .iter()
        .find(|page| page["url"] == url)
        .context("trace fixture page")?["id"]
        .clone();

    let directory = tempfile::tempdir()?;
    let outside = tempfile::NamedTempFile::new_in(env::current_dir()?)?;
    let denied = call_chrome(
        host,
        "performance_start_trace",
        json!({
            "pageId":page_id, "filePath":outside.path(), "autoStop":false
        }),
    )
    .await;
    assert_eq!(denied.is_error, Some(true));
    let started = invoke(
        host,
        "performance_start_trace",
        json!({
            "pageId":page_id, "autoStop":false, "ignoreCache":true
        }),
    )
    .await?;
    assert!(
        text(&started).contains("being recorded"),
        "{:?}",
        started.content
    );
    let duplicate = invoke(
        host,
        "performance_start_trace",
        json!({
            "pageId":page_id, "autoStop":false
        }),
    )
    .await?;
    assert!(text(&duplicate).contains("already running"));
    let wrong_page = invoke(host, "performance_stop_trace", json!({"pageId":other_page})).await?;
    assert!(text(&wrong_page).contains("active performance trace is running on page"));

    sleep(Duration::from_millis(550)).await;
    let snapshot = invoke(host, "take_snapshot", json!({"pageId":page_id})).await?;
    let target = uid(
        &structured(&snapshot)?["snapshot"],
        "Measure an interaction",
    )
    .context("trace interaction button")?;
    invoke(host, "click", json!({"pageId":page_id,"uid":target})).await?;
    let trace = directory.path().join("performance.json.gz");
    let stopped = invoke(
        host,
        "performance_stop_trace",
        json!({
            "pageId":page_id, "filePath":trace
        }),
    )
    .await?;
    assert!(text(&stopped).contains("performance trace has been stopped"));
    if let Some(path) = env::var_os("AGENTBRIDGE_TEST_EXTENDED_TRACE_OUTPUT") {
        let mut saved = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)?;
        std::io::copy(&mut fs::File::open(&trace)?, &mut saved)?;
    }
    let trace_data = structured(&stopped)?;
    let summary = trace_data["traceSummary"]
        .as_str()
        .context("Rust trace summary")?;
    let id = summary
        .lines()
        .find_map(|line| line.strip_prefix("## insight set id: "))
        .context("navigation trace insight set")?;
    let lcp = metric(summary, "LCP")?;
    let inp = metric(summary, "INP")?;
    let cls = metric(summary, "CLS")?;
    assert!(lcp > 0.0 && lcp < 5000.0, "{summary}");
    assert!(inp >= 95.0 && inp < 2000.0, "{summary}");
    assert!(cls > 0.0 && cls < 1.0, "{summary}");
    let mut details = HashMap::new();
    for (name, expected) in [
        ("DocumentLatency", "Document request latency"),
        ("LCPBreakdown", "LCP breakdown"),
        ("INPBreakdown", "INP breakdown"),
        ("CLSCulprits", "Layout shift culprits"),
        ("Viewport", "width=device-width, initial-scale=1"),
        ("CharacterSet", "HTTP Content-Type header charset: present."),
        ("RenderBlocking", "/render-blocking.css"),
    ] {
        assert!(
            trace_data["traceInsights"]
                .as_array()
                .context("Rust insight list")?
                .iter()
                .any(|insight| insight["insightName"] == name)
        );
        let inspected = invoke(
            host,
            "performance_analyze_insight",
            json!({
                "pageId":page_id,"insightSetId":id,"insightName":name
            }),
        )
        .await?;
        assert!(
            structured(&inspected)?["traceInsight"]
                .as_str()
                .is_some_and(|output| output.contains(expected)),
            "{:?}",
            inspected.content
        );
        details.insert(
            name,
            structured(&inspected)?["traceInsight"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    let unknown = invoke(
        host,
        "performance_analyze_insight",
        json!({
            "pageId":page_id,"insightSetId":id,"insightName":"NonexistentInsight"
        }),
    )
    .await?;
    assert!(structured(&unknown)?["error"].as_str().is_some());
    if let Some(node) = legacy_analysis(&trace).await? {
        let native = super::super::performance::inspect_native_trace(
            flate2::read::GzDecoder::new(fs::File::open(&trace)?),
            node["frame"].as_str().context("Pinned trace frame")?,
            &url,
            id,
            EXTENDED_INSIGHTS,
        )?;
        for (name, result) in EXTENDED_INSIGHTS.iter().zip(native.insights) {
            let reference = &node["insights"][name]["output"];
            let status = match &result {
                Ok(output) if reference.as_str() == Some(output.as_str()) => "exact",
                Ok(_) => "different",
                Err(_) => "unavailable",
            };
            eprintln!("Rust-only {name}: {status}");
            if env::var_os("AGENTBRIDGE_TEST_INSIGHT_DETAILS").is_some() {
                eprintln!("Pinned {name}: {}", reference.as_str().unwrap_or_default());
                eprintln!("Native {name}: {}", result.unwrap_or_else(|error| error));
            }
        }
        for name in EXTENDED_INSIGHTS {
            let inspected = invoke(
                host,
                "performance_analyze_insight",
                json!({"pageId":page_id,"insightSetId":id,"insightName":name}),
            )
            .await?;
            let reference = &node["insights"][name];
            let expected = reference["output"]
                .as_str()
                .with_context(|| format!("pinned {name} output: {reference}"))?;
            let actual = structured(&inspected)?["traceInsight"]
                .as_str()
                .with_context(|| {
                    format!("native {name} output: {summary}\n{:?}", inspected.content)
                })?;
            assert_eq!(actual, expected, "{name} same-trace formatted result");
        }
        assert!(node["blockingRequests"].as_array().is_some_and(|requests| {
            requests.iter().any(|url| {
                url.as_str()
                    .is_some_and(|url| url.ends_with("/render-blocking.css"))
            })
        }));
        let rendered = &node["insights"]["RenderBlocking"]["output"];
        let savings = rendered.as_str().and_then(|value| {
            value
                .lines()
                .find(|line| line.contains("Estimated savings:"))
        });
        assert!(
            savings.is_some_and(|line| !line.ends_with("none")),
            "{rendered}"
        );
        let blocking = &node["evidence"]["RenderBlocking"]["metricSavings"];
        for metric in ["FCP", "LCP"] {
            let estimate = blocking[metric]
                .as_f64()
                .with_context(|| format!("missing upstream estimate: {blocking}"))?;
            assert!(estimate.is_finite() && estimate >= 0.0, "{blocking}");
            assert!(
                savings.is_some_and(|line| line.contains(&format!("{metric} {estimate:.0} ms"))),
                "{rendered}"
            );
        }
        eprintln!(
            "Same-trace models and estimated savings: {}",
            node["evidence"]
        );
        let reference = node["summary"].as_str().context("legacy trace summary")?;
        for (name, actual, tolerance) in [("LCP", lcp, 1.0), ("INP", inp, 1.0), ("CLS", cls, 0.011)]
        {
            let expected = metric(reference, name)?;
            assert!(
                (actual - expected).abs() <= tolerance,
                "{name} native {actual}, Node {expected}\nNative\n{summary}\nNode\n{reference}"
            );
        }
        for name in [
            "DocumentLatency",
            "LCPBreakdown",
            "INPBreakdown",
            "CLSCulprits",
        ] {
            assert!(
                node["insights"][name]["output"].as_str().is_some(),
                "{name}: {}",
                node["insights"][name]
            );
        }
        for (name, marker) in [
            ("Viewport", "width=device-width, initial-scale=1"),
            ("CharacterSet", "HTTP Content-Type header charset: present."),
        ] {
            let pinned = node["insights"][name]["output"]
                .as_str()
                .with_context(|| format!("pinned {name} insight"))?;
            assert!(pinned.contains(marker), "{name}: {pinned}");
            assert!(details[name].contains(marker), "{name}: {}", details[name]);
            let compared = if name == "Viewport" {
                "The webpage is "
            } else {
                "HTML meta charset disposition: "
            };
            let line = |output: &str| {
                output
                    .lines()
                    .find_map(|line| line.strip_prefix(compared))
                    .map(str::to_owned)
            };
            let actual = line(&details[name]).with_context(|| format!("Rust {name} details"))?;
            assert_eq!(Some(actual), line(pinned), "{name}");
        }
        for (label, field) in [("TTFB", "ttfb"), ("Render delay", "renderDelay")] {
            let actual = metric(summary, label)?;
            let expected = node["phases"]["lcp"][field]["range"]
                .as_f64()
                .with_context(|| format!("pinned LCP phase {field}"))?
                / 1000.0;
            assert!(
                (actual - expected).abs() <= 0.11,
                "{label}: {actual} vs {expected}"
            );
        }
        for (label, field) in [
            ("Input delay", "inputDelay"),
            ("Processing duration", "mainThreadHandling"),
            ("Presentation delay", "presentationDelay"),
        ] {
            let actual = metric(&details["INPBreakdown"], label)?;
            let expected = node["phases"]["inp"][field]
                .as_f64()
                .with_context(|| format!("pinned INP phase {field}"))?
                / 1000.0;
            assert!(
                (actual - expected).abs() <= 1.0,
                "{label}: {actual} vs {expected}"
            );
        }
        let server = details["DocumentLatency"]
            .lines()
            .find_map(|line| {
                line.split_once("(observed ")
                    .and_then(|(_, value)| value.split_once(' '))
                    .map(|(time, _)| time)
            })
            .context("native document response time")?
            .parse::<f64>()?;
        let expected = node["phases"]["server"]
            .as_f64()
            .context("pinned document response time")?;
        assert!(
            (server - expected).abs() <= 1.0,
            "document server response {server} vs {expected}"
        );
        eprintln!(
            "LCP {lcp} ms, INP {inp} ms and CLS {cls:.2} on the same raw Chrome trace matched the pinned provider"
        );
    }

    let no_active = invoke(host, "performance_stop_trace", json!({"pageId":page_id})).await?;
    assert!(text(&no_active).contains("no active performance trace"));
    let automatic_path = directory.path().join("automatic.json");
    let automatic = invoke(
        host,
        "performance_start_trace",
        json!({"pageId":page_id,"filePath":automatic_path}),
    )
    .await?;
    assert!(
        metric(
            structured(&automatic)?["traceSummary"]
                .as_str()
                .context("automatic trace summary")?,
            "LCP"
        )? > 0.0
    );
    assert!(fs::metadata(automatic_path)?.len() > 0);
    invoke(host, "close_page", json!({"pageId":page_id})).await?;
    for (fixture, priority) in [("hero-eager", true), ("hero-late", false)] {
        image_discovery(host, &format!("{base}/{fixture}"), priority).await?;
    }
    Ok(())
}

fn bundle(id: &str) -> ([(&'static str, &'static str); 1], String) {
    // Both generated bundles contain the same attributed module. The
    // transpiled constructors execute and use the Babel-style class guard.
    let mut code = String::from(
        r#"(()=>{function _classCallCheck(a,n){if(!(a instanceof n))throw new TypeError("Cannot call a class as a function");}"#,
    );
    for index in 0..300 {
        code.push_str(&format!(
            "function Item{index}(v){{_classCallCheck(this,Item{index});this.value=v;}}"
        ));
    }
    code.push_str(&format!(
        "document.documentElement.dataset.bundle{id}=new Item299('loaded').value;}})();"
    ));
    let map = json!({
        "version":3, "sources":["/src/shared-transpiled-module.js"], "names":[], "mappings":"AAAA"
    });
    code.push_str(&format!(
        "\n//# sourceMappingURL=data:application/json;base64,{}\n",
        STANDARD.encode(map.to_string())
    ));
    ([("content-type", "text/javascript")], code)
}

async fn positive_insights(host: &Host, url: &str, directory: &Path) -> Result<()> {
    let open = invoke(host, "new_page", json!({"url":url})).await?;
    let page = structured(&open)?["pages"]
        .as_array()
        .context("positive fixture tab list")?
        .iter()
        .find(|page| page["url"] == url)
        .context("positive fixture tab")?["id"]
        .clone();
    invoke(
        host,
        "emulate",
        json!({"pageId":page,"cpuThrottlingRate":4,"networkConditions":"Fast 4G"}),
    )
    .await?;
    let path = directory.join("positive-insights.json.gz");
    let stopped = invoke(
        host,
        "performance_start_trace",
        json!({"pageId":page,"reload":true,"autoStop":true,"ignoreCache":true,"filePath":path}),
    )
    .await?;
    if let Some(artifact_path) = env::var_os("AGENTBRIDGE_TEST_TRACE_OUTPUT") {
        let mut saved = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(artifact_path)?;
        std::io::copy(&mut fs::File::open(&path)?, &mut saved)?;
    }
    let node = legacy_analysis(&path)
        .await?
        .context("Pinned processor for positive trace")?;
    let graph = &node["lanternGraph"];
    if let Some(output) = env::var_os("AGENTBRIDGE_TEST_LANTERN_GRAPH_OUTPUT") {
        let saved = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(output)?;
        serde_json::to_writer(saved, graph)?;
    }
    let (baseline_ms, fcp_ms, lcp_ms) =
        super::super::performance::replay_lantern_graph(graph.clone())
            .context("Rust Lantern graph replay")?;
    let reference_baseline = graph["baseline"]
        .as_f64()
        .context("Pinned Lantern baseline")?;
    let reference_fcp = graph["savings"]["FCP"]
        .as_u64()
        .context("Pinned Lantern FCP savings")?;
    let reference_lcp = graph["savings"]["LCP"]
        .as_u64()
        .context("Pinned Lantern LCP savings")?;
    let replay_matches = (baseline_ms - reference_baseline).abs() < 1e-7
        && (fcp_ms, lcp_ms) == (reference_fcp, reference_lcp);
    eprintln!(
        "Lantern Rust replay on the pinned dependency graph: baseline {baseline_ms:.3} ms, FCP/LCP savings {fcp_ms}/{lcp_ms} ms; upstream baseline {reference_baseline:.3} ms, FCP/LCP savings {reference_fcp}/{reference_lcp} ms; matched={replay_matches}"
    );
    let summary = structured(&stopped)?["traceSummary"]
        .as_str()
        .context("Positive fixture summary")?;
    let id = summary
        .lines()
        .find_map(|line| line.strip_prefix("## insight set id: "))
        .context("Positive fixture insight set")?;
    let mut missing = Vec::new();
    if !replay_matches {
        missing.push("RenderBlocking Rust Lantern replay");
    }
    let browser_frame = node["frame"].as_str().context("Pinned trace frame")?;
    eprintln!(
        "Pinned scripts in the duplicate fixture: {}",
        node["duplicateFixtureScripts"]
    );
    let names = [
        "DOMSize",
        "DuplicatedJavaScript",
        "LegacyJavaScript",
        "SlowCSSSelector",
        "RenderBlocking",
    ];
    let trace = flate2::read::GzDecoder::new(fs::File::open(&path)?);
    let native_evidence =
        super::super::performance::inspect_native_trace(trace, browser_frame, url, id, &names)?;
    for (name, detail) in names.into_iter().zip(native_evidence.insights) {
        let expected = node["insights"][name]["output"]
            .as_str()
            .context("Pinned positive insight")?;
        let actual = invoke(
            host,
            "performance_analyze_insight",
            json!({"pageId":page,"insightSetId":id,"insightName":name}),
        )
        .await?;
        let public_native = structured(&actual)?["traceInsight"]
            .as_str()
            .context("Native analysis tool output")?;
        assert_eq!(
            Some(public_native),
            detail.as_deref().ok(),
            "{name} must use the same native parser in the hybrid host"
        );
        let evidence = &node["evidence"][name];
        eprintln!("Positive trace {name}: {evidence}\n{expected}");
        let detected = match name {
            "RenderBlocking" => ["FCP", "LCP"].iter().any(|metric| {
                evidence["metricSavings"][metric]
                    .as_f64()
                    .is_some_and(|ms| ms > 0.0)
            }),
            "SlowCSSSelector" => {
                evidence["selectorMatchAttempts"]
                    .as_u64()
                    .is_some_and(|count| count > 0)
                    && evidence["hasCostlySelector"] == true
            }
            _ => evidence["relatedCount"]
                .as_u64()
                .is_some_and(|count| count > 0),
        };
        if !detected && name != "DuplicatedJavaScript" {
            missing.push(name);
        }
        if matches!(
            name,
            "LegacyJavaScript" | "DuplicatedJavaScript" | "RenderBlocking"
        ) {
            let agreed = match (name, &detail) {
                ("LegacyJavaScript" | "RenderBlocking", Ok(native)) => {
                    let matched = detected && native == expected;
                    eprintln!("Native {name} full public output matched pinned output: {matched}");
                    if !matched {
                        eprintln!("Native {name}: {native}");
                    }
                    matched
                }
                ("DuplicatedJavaScript", Ok(native)) => {
                    let scripts = node["duplicateFixtureScripts"]
                        .as_array()
                        .context("Recorded inline maps")?;
                    let unresolved = scripts.len() == 2
                        && scripts.iter().all(|script| {
                            script["hasInlineMap"] == true && script["resolved"] == false
                        });
                    let public_matches =
                        !detected && unresolved && native.trim() == expected.trim();
                    let mut expected_internal: Vec<(String, usize)> =
                        serde_json::from_value(node["resolvedDuplicateFindings"].clone())
                            .context("Duplicate findings with explicit inline map resolution")?;
                    expected_internal.sort();
                    let mut native_internal = native_evidence.inline_duplicate_findings.clone();
                    native_internal.sort();
                    let internal_matches =
                        !expected_internal.is_empty() && native_internal == expected_internal;
                    eprintln!(
                        "DuplicatedJavaScript public finding matched={public_matches}; resolved internal findings matched={internal_matches}; upstream={expected_internal:?}, Rust={native_internal:?}"
                    );
                    public_matches && internal_matches
                }
                (_, detail) => {
                    eprintln!("Native {name} unavailable: {detail:?}");
                    false
                }
            };
            if !agreed {
                missing.push(match name {
                    "LegacyJavaScript" => "LegacyJavaScript Rust public output",
                    "DuplicatedJavaScript" => "DuplicatedJavaScript Rust inline maps",
                    _ => "RenderBlocking Rust public output",
                });
            }
        }
        if matches!(name, "DOMSize" | "SlowCSSSelector") && detected {
            let native = detail.map_err(anyhow::Error::msg)?;
            if native == expected {
                eprintln!(
                    "Rust {name} matched the positive same-trace fixture with the Node backend disabled"
                );
            } else {
                eprintln!("Rust {name} differs without Node: {native}");
                missing.push(if name == "DOMSize" {
                    "DOMSize Rust agreement"
                } else {
                    "SlowCSSSelector Rust agreement"
                });
            }
        }
    }
    ensure!(
        missing.is_empty(),
        "Positive trace parity checks failed: {missing:?}"
    );
    Ok(())
}

async fn image_discovery(host: &Host, url: &str, expected: bool) -> Result<()> {
    let opened = invoke(host, "new_page", json!({"url":url})).await?;
    let page = structured(&opened)?["pages"]
        .as_array()
        .context("page list")?
        .iter()
        .find(|page| page["url"] == url)
        .context("LCP discovery fixture")?["id"]
        .clone();
    invoke(
        host,
        "performance_start_trace",
        json!({"pageId":page,"autoStop":false,"ignoreCache":true}),
    )
    .await?;
    sleep(Duration::from_millis(1200)).await;
    let directory = tempfile::tempdir()?;
    let trace = directory.path().join("image-discovery.json.gz");
    let stopped = invoke(
        host,
        "performance_stop_trace",
        json!({"pageId":page,"filePath":trace}),
    )
    .await?;
    let summary = structured(&stopped)?["traceSummary"]
        .as_str()
        .context("image trace summary")?;
    let id = summary
        .lines()
        .find_map(|line| line.strip_prefix("## insight set id: "))
        .context("image trace set")?;
    let analyzed = invoke(
        host,
        "performance_analyze_insight",
        json!({"pageId":page,"insightSetId":id,"insightName":"LCPDiscovery"}),
    )
    .await?;
    let output = structured(&analyzed)?["traceInsight"]
        .as_str()
        .with_context(|| {
            format!(
                "missing LCP discovery for {url}: {summary}\nEvidence: {:?}",
                image_trace_evidence(&trace)
            )
        })?;
    assert!(output.contains("/hero.png"), "{output}");
    let state = if expected { "passed" } else { "failed" };
    for label in [
        "High fetch priority on image",
        "Request discoverable in initial HTML or preload",
        "Lazy loading not applied",
    ] {
        assert!(output.contains(&format!("{label}: {state}")), "{output}");
    }
    if let Some(legacy) = legacy_analysis(&trace).await? {
        let reference = &legacy["imageDiscovery"];
        assert_eq!(
            reference["checklist"],
            json!([expected, expected, expected]),
            "{reference}"
        );
        let measured = metric(output, "Discovery delay")?;
        let expected = reference["delayMs"]
            .as_f64()
            .context("pinned LCP discovery delay")?;
        assert!(
            (measured - expected).abs() <= 1.0,
            "LCP discovery delay {measured} ms vs {expected} ms from the same trace"
        );
        eprintln!(
            "LCP discovery matched the pinned priority, discoverability and lazy-load checklist for {url}, with measured delay {measured} ms"
        );
    }
    invoke(host, "close_page", json!({"pageId":page})).await?;
    Ok(())
}

fn hero_png() -> Result<Vec<u8>> {
    // Give Chrome a real image with enough visible detail to qualify for LCP.
    let mut pixels = Vec::with_capacity(640 * 480 * 3);
    for y in 0..480_u32 {
        for x in 0..640_u32 {
            pixels.extend([
                (x * 11 + y * 3) as u8,
                (x * 5 + y * 13) as u8,
                ((x * 7) ^ (y * 17)) as u8,
            ]);
        }
    }
    let mut bytes = Vec::new();
    {
        let mut image = png::Encoder::new(&mut bytes, 640, 480);
        image.set_color(png::ColorType::Rgb);
        image.set_depth(png::BitDepth::Eight);
        image.write_header()?.write_image_data(&pixels)?;
    }
    Ok(bytes)
}

fn image_trace_evidence(trace: &Path) -> Result<Vec<Value>> {
    let trace: Value =
        serde_json::from_reader(flate2::read::GzDecoder::new(fs::File::open(trace)?))?;
    Ok(trace["traceEvents"]
        .as_array()
        .context("trace events")?
        .iter()
        .filter_map(|event| {
            let name = event["name"].as_str()?;
            let data = &event["args"]["data"];
            (name.contains("Paint::")
                || data["url"]
                    .as_str()
                    .is_some_and(|url| url.ends_with("/hero.png")))
            .then(|| json!({"name":name,"ts":event["ts"],"pid":event["pid"],"data":data}))
        })
        .take(15)
        .collect())
}

async fn legacy_analysis(trace: &Path) -> Result<Option<Value>> {
    let Some(root) = env::var_os("AGENTBRIDGE_TEST_EXTERNAL_ROOT") else {
        return Ok(None);
    };
    let manifest: Value =
        serde_json::from_slice(&fs::read(PathBuf::from(root).join("providers.json"))?)?;
    let installed = &manifest["Servers"]["chrome-devtools"];
    ensure!(
        installed["Version"] == "1.14.0",
        "expected legacy parity version"
    );
    let entry = Path::new(
        installed["EntryPoint"]
            .as_str()
            .context("legacy entry point")?,
    );
    let analyzer = entry
        .ancestors()
        .nth(2)
        .context("legacy source directory")?
        .join("processors")
        .join("PerformanceTrace.js");
    let binary = installed["Command"]
        .as_str()
        .context("legacy runtime executable")?;
    let mut command = Command::new(binary);
    command.kill_on_drop(true).creation_flags(0x08000000)
        .args(["--input-type=module", "-e", r#"
import {readFileSync} from 'node:fs';
import {registerHooks} from 'node:module';
import {pathToFileURL} from 'node:url';
import {gunzipSync} from 'node:zlib';
const [modulePath, file] = process.argv.slice(1);
const moduleUrl = pathToFileURL(modulePath);
const browserUrl = new URL('../third_party/browser.js', moduleUrl);
const lanternContexts = [];
globalThis.agentBridgeFixtureLantern = lanternContexts;
// Test-only export of the pinned SourceMap class. The public parser
// still runs unchanged and receives no source map resolver.
const hook = registerHooks({
  load(url, context, nextLoad) {
    const loaded = nextLoad(url, context);
    if (url !== browserUrl.href) return loaded;
    const original = Buffer.from(loaded.source).toString();
    const bindings = [...original.matchAll(/\bSourceMap:\(\)=>([\w$]+)/g)];
    if (bindings.length !== 1) throw new Error('Unexpected pinned SourceMap export');
    const entry = 'function ZHe(n,e,t){if(!e.lantern)return;';
    if (original.split(entry).length !== 2) throw new Error('Unexpected pinned RenderBlocking estimator');
    const observed = original.replace(entry, entry +
      'globalThis.agentBridgeFixtureLantern.push({navigation:e.navigation,lantern:e.lantern,imageLcp:n.LargestImagePaint.lcpRequestByNavigationId.has(e.navigationId)});');
    return {...loaded, source: observed + '\nexport {' + bindings[0][1] + ' as FixtureSourceMap};\n'};
  }
});
const {DevTools, FixtureSourceMap} = await import(browserUrl);
hook.deregister();
const {overrideDevToolsGlobals} = await import(new URL('../devtools/DevtoolsUtils.js', moduleUrl));
overrideDevToolsGlobals({loadResource: async () => { throw new Error('The trace fixture has no external resources'); }});
const {parseRawTraceBuffer, getTraceSummary, getInsightOutput} = await import(moduleUrl);
const raw = gunzipSync(readFileSync(file));
const parsed = await parseRawTraceBuffer(raw);
if (parsed.error) throw new Error(parsed.error);
const extended = ['Cache', 'DOMSize', 'DuplicatedJavaScript', 'FontDisplay', 'ForcedReflow', 'ImageDelivery',
  'LegacyJavaScript', 'ModernHTTP', 'NetworkDependencyTree', 'SlowCSSSelector', 'ThirdParties', 'RenderBlocking'];
const keys = ['DocumentLatency', 'LCPBreakdown', 'INPBreakdown', 'CLSCulprits', 'Viewport', 'CharacterSet', ...extended];
const sets = Array.from(parsed.insights.values());
const insightSet = sets.find(set => set.navigation && set.model.LCPBreakdown?.lcpMs);
if (!insightSet) throw new Error(JSON.stringify(sets.map(set => ({
  id: set.id, url: set.url, errors: Object.fromEntries(Object.entries(set.modelErrors).map(([name, error]) => [name, String(error)]))
}))));
const {id, model: fixture} = insightSet;
const lantern = lanternContexts.find(item => item.navigation === insightSet.navigation)?.lantern;
function exportLantern() {
  if (!lantern || !fixture?.RenderBlocking?.metricSavings) return undefined;
  const fcp = lantern.metrics.firstContentfulPaint;
  const graph = fcp.optimisticGraph;
  const options = lantern.simulator.getOptions();
  const nodes = [];
  graph.traverse(node => {
    const entry = {id:node.id, startMicros: node.startTime, dependencies: node.getDependencies().map(dep => dep.id),
      dependents: node.getDependents().map(dependent => dependent.id)};
    if (node.type === 'cpu') {
      entry.work = {kind:'cpu', durationMicros:node.duration, layout:node.didPerformLayout()};
    } else {
      const request = node.request;
      entry.work = {
        kind:'request', origin: request.parsedURL.securityOrigin,
        host:request.parsedURL.host, scheme:request.parsedURL.scheme, protocol:request.protocol,
        priority:request.priority, transferSize:request.transferSize, resourceSize:request.resourceSize ?? 0,
        networkStart:request.networkRequestTime, networkEnd:request.networkEndTime,
        fromDisk:node.fromDiskCache, nonNetwork:node.isNonNetworkProtocol,
        rawId:request.rawRequest?.args.data.requestId ?? request.requestId,
        redirects:(request.redirects ?? []).map(item => item.requestId),
        redirectDestination:Boolean(request.redirectDestination)
      };
    }
    nodes.push(entry);
  });
  const metric = fixture.RenderBlocking;
  return {
    root:graph.getRootNode().id, nodes,
    blocked:metric.renderBlockingRequests.map(request => request.args.data.requestId),
    imageLcp: Boolean(lanternContexts.find(item => item.navigation === insightSet.navigation)?.imageLcp
      ?? fixture.LCPBreakdown?.lcpRequest),
    options:{
      rtt:options.rtt, throughput:options.throughput, maximumConcurrentRequests:options.maximumConcurrentRequests,
      cpuSlowdownMultiplier:options.cpuSlowdownMultiplier, layoutTaskMultiplier:options.layoutTaskMultiplier,
      additionalRttByOrigin:Object.fromEntries(options.additionalRttByOrigin),
      serverResponseTimeByOrigin:Object.fromEntries(options.serverResponseTimeByOrigin)
    },
    baseline:lantern.simulator.simulate(graph).timeInMs,
    savings:metric.metricSavings,
  };
}
const inp = fixture?.INPBreakdown?.longestInteractionEvent;
const discovery = fixture?.LCPDiscovery;
const summary = getTraceSummary(parsed);
const publicInsights = Object.fromEntries(keys.map(key => [key, getInsightOutput(parsed, id, key)]));
const lanternGraph = duplicateScriptsOnFixture() ? exportLantern() : undefined;
function duplicateScriptsOnFixture() {
  return fixture?.DuplicatedJavaScript?.scripts.some(script => /\/positive-bundle-[ab]\.js$/.test(script.url));
}
const duplicateScripts = fixture?.DuplicatedJavaScript?.scripts
  .filter(script => /\/positive-bundle-[ab]\.js$/.test(script.url));
let resolvedDuplicateFindings;
if (duplicateScripts?.length) {
  const {parseTraceEventsFromBuffer} = await import(new URL('./ChunkedTraceParser.js', moduleUrl));
  const {events, metadata} = parseTraceEventsFromBuffer(raw);
  const model = DevTools.TraceEngine.TraceModel.Model.createWithAllHandlers();
  await model.parse(events, {metadata, resolveSourceMap: async ({sourceUrl, scriptUrl, sourceMapUrl}) => {
    const header = 'data:application/json;base64,';
    if (!sourceMapUrl.startsWith(header)) return null;
    const map = JSON.parse(Buffer.from(sourceMapUrl.slice(header.length), 'base64').toString());
    return new FixtureSourceMap(sourceUrl || scriptUrl, sourceMapUrl, map, console, null);
  }});
  const resolved = model.parsedTrace()?.insights?.get(id)?.model.DuplicatedJavaScript;
  if (!resolved) throw new Error('Missing duplicate insight after explicit inline source-map resolution');
  resolvedDuplicateFindings = Array.from(resolved.duplicationGroupedByNodeModules,
    ([source, finding]) => [source, finding.estimatedDuplicateBytes]);
}
console.log(JSON.stringify({
  frame: fixture?.DOMSize?.frameId,
  summary,
  blockingRequests: fixture?.RenderBlocking?.renderBlockingRequests.map(request => request.args.data.url),
  duplicateFixtureScripts: duplicateScripts?.map(script => ({
    hasInlineMap: Boolean(script.sourceMapUrl?.startsWith('data:application/json;base64,')),
    mapElided: script.sourceMapUrlElided ?? false,
    resolved: Boolean(script.sourceMap),
  })),
  resolvedDuplicateFindings,
  lanternGraph,
  evidence: Object.fromEntries(extended.map(key => [key, {
    state: fixture?.[key]?.state, warnings: fixture?.[key]?.warnings,
    metricSavings: fixture?.[key]?.metricSavings,
    selectorMatchAttempts: fixture?.[key]?.totalMatchAttempts,
    hasCostlySelector: Boolean(fixture?.[key]?.topSelectorElapsedMs),
    relatedCount: fixture?.[key]?.relatedEvents?.size ?? fixture?.[key]?.relatedEvents?.length,
    modelFields: fixture?.[key] && Object.keys(fixture[key]).filter(field =>
      !['strings', 'title', 'description', 'docs', 'category', 'insightKey'].includes(field))
  }])),
  insights: publicInsights,
  imageDiscovery: discovery?.checklist && {
    checklist: [discovery.checklist.priorityHinted.value, discovery.checklist.requestDiscoverable.value, discovery.checklist.eagerlyLoaded.value],
    delayMs: (discovery.lcpRequest.ts - discovery.earliestDiscoveryTimeTs) / 1000
  },
  phases: {
    lcp: fixture?.LCPBreakdown?.subparts,
    inp: inp && {inputDelay: inp.inputDelay, mainThreadHandling: inp.mainThreadHandling, presentationDelay: inp.presentationDelay},
    server: fixture?.DocumentLatency?.data?.serverResponseTime
  }
}));
"#]).arg(analyzer).arg(trace);
    let output = timeout(Duration::from_secs(45), command.output()).await??;
    ensure!(
        output.status.success(),
        "legacy trace parser: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = serde_json::from_slice(&output.stdout).context("legacy trace parser JSON")?;
    Ok(Some(value))
}

fn metric(text: &str, name: &str) -> Result<f64> {
    let prefix = format!("- {name}: ");
    let field = text
        .lines()
        .find_map(|line| line.trim().strip_prefix(&prefix))
        .with_context(|| format!("{name} measurement in {text}"))?;
    Ok(field
        .split_whitespace()
        .next()
        .context("metric value")?
        .trim_end_matches(',')
        .parse()?)
}

async fn invoke(host: &Host, name: &str, args: Value) -> Result<CallToolResult> {
    let result = call_chrome(host, name, args).await;
    ensure!(
        result.is_error != Some(true),
        "{name}: {:?}",
        result.content
    );
    Ok(result)
}

fn structured(result: &CallToolResult) -> Result<&Value> {
    result
        .structured_content
        .as_ref()
        .context("structured trace response")
}

fn text(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|item| item.as_text().map(|item| item.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn uid<'a>(entry: &'a Value, name: &str) -> Option<&'a Value> {
    if entry["name"] == name {
        entry.get("id")
    } else {
        entry["children"]
            .as_array()?
            .iter()
            .find_map(|child| uid(child, name))
    }
}

struct Server(tokio::task::JoinHandle<std::io::Result<()>>);
impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}
