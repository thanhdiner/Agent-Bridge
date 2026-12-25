use super::*;
use std::time::Instant;

async fn read(a: &Arc<Agent>, name: &str, args: Value) -> ToolResult {
    let t = TOOLS.iter().find(|t| t.name == name).unwrap();
    t.validate_local(args.as_object().unwrap())?;
    a.execute(t, args).await
}
#[test]
fn compact_schema_is_optional() {
    for name in [
        "window_list",
        "process_list",
        "ui_tree",
        "ui_find",
        "screen_screenshot",
        "window_screenshot",
    ] {
        let tool = TOOLS.iter().find(|t| t.name == name).unwrap();
        let schema = tool.schema();
        assert_eq!(schema["properties"]["compact"]["default"], false);
        assert!(
            !schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("compact"))
        );
    }
}

#[tokio::test]
async fn compact_list_pages() {
    let a = Arc::new(Agent::new(Workspaces::new(vec![]).unwrap(), true));
    let first = read(&a, "process_list", json!({"maxResults":1}))
        .await
        .unwrap();
    assert!(first.get("nextOffset").is_none());
    let b = read(&a, "process_list", json!({"maxResults":1,"compact":true}))
        .await
        .unwrap();
    assert_eq!(b["nextOffset"], 1);
    let c = read(&a, "process_list", json!({"maxResults":1,"offset":1}))
        .await
        .unwrap();
    assert_ne!(
        b["processes"][0]["processId"],
        c["processes"][0]["processId"]
    );
    assert!(
        read(&a, "screen_screenshot", json!({"ifFrameHash":"not-a-hash"}))
            .await
            .is_err()
    );
}

#[tokio::test]
#[ignore = "Direct desktop benchmark. Explicit HWND/PID and stable visible region required."]
async fn compact_direct_benchmark() {
    desktop::enable_physical_coordinates();
    let hwnd = std::env::var("AB_TEST_AGY_HWND").unwrap();
    let pid = std::env::var("AB_TEST_AGY_PID")
        .unwrap()
        .parse::<u32>()
        .unwrap();
    let a = Arc::new(Agent::new(Workspaces::new(vec![]).unwrap(), true));
    let tree = json!({"windowHandle":hwnd,"expectedProcessId":pid,"maxDepth":12,"maxNodes":500});
    let mut small = tree.clone();
    small["compact"] = json!(true);
    let mut page = small.clone();
    page["limit"] = json!(20);
    let mut find = small.clone();
    find.as_object_mut().unwrap().remove("maxNodes");
    find["controlType"] = json!("Button");
    find["maxResults"] = json!(1);
    let f = read(&a, "ui_find", find.clone()).await.unwrap();
    assert_eq!(f["matches"][0]["occurrenceIndex"], 0);
    find["offset"] = f["nextOffset"].clone();
    assert_eq!(
        read(&a, "ui_find", find).await.unwrap()["matches"][0]["occurrenceIndex"],
        1
    );
    let filtered = read(
        &a,
        "window_list",
        json!({"compact":true,"processName":"Antigravity","maxWindows":1}),
    )
    .await
    .unwrap();
    assert_eq!(filtered["windows"][0]["processId"], pid);
    assert!(filtered["windows"][0].get("windowHandleDecimal").is_none());
    let list = read(&a, "window_list", json!({"compact":true,"maxWindows":1}))
        .await
        .unwrap();
    assert_eq!(list["nextOffset"], 1);
    let more = read(&a, "window_list", json!({"offset":1,"maxWindows":1}))
        .await
        .unwrap();
    assert_ne!(
        list["windows"][0]["windowHandle"],
        more["windows"][0]["windowHandle"]
    );
    let paged = read(&a, "ui_tree", page.clone()).await.unwrap();
    let mut second = page.clone();
    second["offset"] = json!(20);
    assert_eq!(paged["nextOffset"], 20);
    let next = read(&a, "ui_tree", second).await.unwrap();
    assert_eq!(next["offset"], 20);
    assert!(next["nodes"].as_array().unwrap().len() > 0);
    let win = json!({"windowHandle":hwnd,"expectedProcessId":pid,"x":20,"y":40,"width":480,"height":240,"compact":true});
    let crop = json!({"x":20,"y":40,"width":800,"height":450,"compact":true});
    let reduced = json!({"x":20,"y":40,"width":800,"height":450,"maxWidth":640,"compact":true});
    let ref_frame = read(&a, "screen_screenshot", reduced.clone())
        .await
        .unwrap();
    assert_eq!(ref_frame["width"], 640);
    assert_eq!(ref_frame["height"], 360);
    assert!(ref_frame["pngBase64"].is_string());
    let mut changed = crop.clone();
    changed["ifFrameHash"] = ref_frame["frameHash"].clone();
    assert_eq!(
        read(&a, "screen_screenshot", changed).await.unwrap()["unchanged"],
        false
    );
    let mut previous = Value::Null;
    let mut samples = std::collections::BTreeMap::<&str, Vec<(usize, u128)>>::new();
    let mut misses = 0;
    for i in 0..6 {
        for (label, name, mut args) in [
            ("windows", "window_list", json!({})),
            ("windows-compact", "window_list", json!({"compact":true})),
            (
                "windows-filter",
                "window_list",
                json!({"compact":true,"processName":"Antigravity"}),
            ),
            ("tree", "ui_tree", tree.clone()),
            ("tree-compact", "ui_tree", small.clone()),
            ("tree-page", "ui_tree", page.clone()),
            ("desktop", "screen_screenshot", json!({})),
            (
                "desktop-small",
                "screen_screenshot",
                json!({"maxWidth":1280,"maxHeight":800}),
            ),
            ("window-crop", "window_screenshot", win.clone()),
            ("crop", "screen_screenshot", crop.clone()),
            ("crop-small", "screen_screenshot", reduced.clone()),
            ("unchanged", "screen_screenshot", reduced.clone()),
        ] {
            if label == "unchanged" {
                args["ifFrameHash"] = previous.take();
            }
            let t = Instant::now();
            let data = read(&a, name, args).await.unwrap();
            if label == "crop-small" {
                previous = data["frameHash"].clone();
            }
            if label == "unchanged" {
                if data["unchanged"] != true {
                    misses += 1;
                    continue;
                }
                assert!(data.get("pngBase64").is_none() && data.get("sha256").is_none());
            }
            if i == 0 {
                eprintln!(
                    "{label} count={} visited={} trunc={} size={}x{}",
                    data.get("nodeCount").unwrap_or(&data["count"]),
                    data["visitedNodes"],
                    data["truncated"],
                    data["width"],
                    data["height"]
                );
                if label == "desktop" {
                    assert!(data.get("frameHash").is_none() && data["monitors"].is_array());
                }
                if label == "tree" {
                    assert!(data["root"]["children"].is_array());
                }
                if label == "windows" {
                    assert!(data["windows"][0]["windowHandleDecimal"].is_string());
                }
            }
            let bytes = serde_json::to_vec(&crate::shared::success(data))
                .unwrap()
                .len();
            if i > 0 {
                samples
                    .entry(label)
                    .or_default()
                    .push((bytes, t.elapsed().as_micros()));
            }
        }
    }
    for (name, r) in &samples {
        let mut bytes: Vec<_> = r.iter().map(|x| x.0).collect();
        let mut times: Vec<_> = r.iter().map(|x| x.1).collect();
        bytes.sort();
        times.sort();
        eprintln!(
            "{name} n={} bytes={} p50_us={}",
            r.len(),
            bytes[r.len() / 2],
            times[r.len() / 2]
        );
    }
    eprintln!("changed frames incl. warmup={misses}");
    assert!(
        samples.contains_key("unchanged"),
        "Choose a stable desktop area"
    );
}

#[tokio::test]
async fn compact_file_pages_preserve_paths() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    for name in ["first.txt", "second.txt", "skip.log"] {
        std::fs::write(dir.path().join(name), "keyword").unwrap();
    }
    let a = Arc::new(Agent::new(
        Workspaces::new(vec![crate::files::WorkspaceConfig {
            alias: "compact".into(),
            path: dir.path().to_owned(),
            writable: false,
            description: None,
        }])
        .unwrap(),
        false,
    ));
    for (tool, field, key) in [
        ("fs_list", "files", "maxEntries"),
        ("fs_tree", "entries", "maxEntries"),
        ("fs_search", "matches", "maxResults"),
    ] {
        let mut args = json!({"path":dir.path()});
        if tool == "fs_search" {
            args["query"] = json!("keyword");
        }
        let full = read(&a, tool, args.clone()).await.unwrap();
        assert_eq!(full[field].as_array().unwrap().len(), 3);
        assert!(full.get("nextOffset").is_none());
        args[key] = json!(1);
        args["compact"] = json!(true);
        args["nameContains"] = json!(".TXT");
        let first = read(&a, tool, args.clone()).await.unwrap();
        assert_eq!(first["nextOffset"], 1);
        args["offset"] = first["nextOffset"].clone();
        let second = read(&a, tool, args).await.unwrap();
        assert_eq!(second["truncated"], false);
        assert!(second.get("nextOffset").is_none());
        let path_key = if tool == "fs_list" {
            "name"
        } else {
            "relativePath"
        };
        assert_ne!(first[field][0][path_key], second[field][0][path_key]);
        for result in [first, second] {
            let entry = &result[field][0];
            assert!(entry.get("path").is_none() && entry.get("fullPath").is_none());
            assert!(dir.path().join(entry[path_key].as_str().unwrap()).is_file());
        }
    }
}

#[tokio::test]
#[ignore = "Private local benchmark, HWND and process ID required. No image or OCR content is printed."]
async fn efficiency_desktop_bench() {
    desktop::enable_physical_coordinates();
    let hwnd = std::env::var("AB_TEST_AGY_HWND").unwrap();
    let pid = std::env::var("AB_TEST_AGY_PID")
        .unwrap()
        .parse::<u32>()
        .unwrap();
    let a = Arc::new(Agent::new(Workspaces::new(vec![]).unwrap(), true));
    let tree = json!({"windowHandle":hwnd,"expectedProcessId":pid,"compact":true,"maxDepth":12,"cacheMs":3000});
    let trigger = json!({"windowHandle":hwnd,"expectedProcessId":pid,"controlType":"Button","timeoutMs":2000});
    let screen = json!({"x":20,"y":40,"width":800,"height":450});
    for (label, tool, mut args) in [
        ("ui-cache", "ui_tree", tree),
        (
            "windows-cache",
            "window_list",
            json!({"compact":true,"cacheMs":3000}),
        ),
        ("wait", "wait_for", trigger.clone()),
        ("rgb", "screen_screenshot", screen.clone()),
        ("gray", "screen_screenshot", screen.clone()),
        ("ocr", "screen_screenshot", screen.clone()),
        ("diff", "screen_screenshot", screen),
    ] {
        if label == "gray" {
            args["grayscale"] = json!(true);
        }
        if label == "ocr" {
            args["ocr"] = json!("only");
        }
        if label == "diff" {
            args["diff"] = json!(true);
        }
        let mut times = vec![];
        let mut bytes = 0;
        for i in 0..6 {
            let t = Instant::now();
            let v = read(&a, tool, args.clone()).await.unwrap();
            if label == "ocr" {
                assert!(v["text"].is_string() && v.get("pngBase64").is_none());
                if i == 0 {
                    eprintln!("OCR chars={}", v["text"].as_str().unwrap().chars().count());
                }
            }
            if label.ends_with("cache") {
                assert_eq!(v["cacheHit"], i > 0);
            }
            bytes = serde_json::to_vec(&crate::shared::success(v))
                .unwrap()
                .len();
            if i > 0 {
                times.push(t.elapsed().as_micros())
            } else if label.ends_with("cache") {
                eprintln!("{label} cold={}us", t.elapsed().as_micros())
            }
        }
        times.sort();
        eprintln!("{label} {bytes}B p50={}us", times[2]);
        if label.ends_with("cache") {
            args["refresh"] = json!(true);
            assert_eq!(read(&a, tool, args).await.unwrap()["cacheHit"], false);
        }
    }
    let window = read(
        &a,
        "wait_for",
        json!({"windowHandle":hwnd,"expectedProcessId":pid,"timeoutMs":2000}),
    )
    .await
    .unwrap();
    assert_eq!(window["windowFound"], true);
    let args = json!({"compact":true,"cacheMs":2000,"maxWindows":2});
    let _ = read(&a, "window_list", args.clone()).await.unwrap();
    let tool = TOOLS.iter().find(|t| t.name == "window_list").unwrap();
    let other = desktop::holds::Session::default();
    assert_eq!(
        a.execute_as(tool, args, other.owner()).await.unwrap()["cacheHit"],
        false
    );
    let expiry = json!({"compact":true,"cacheMs":30,"maxWindows":3});
    assert_eq!(
        read(&a, "window_list", expiry.clone()).await.unwrap()["cacheHit"],
        false
    );
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    assert_eq!(
        read(&a, "window_list", expiry).await.unwrap()["cacheHit"],
        false
    );
    let mut missing = trigger;
    missing["name"] = json!("zzz-nonexistent-compact-fixture");
    missing["timeoutMs"] = json!(150);
    let err = read(&a, "wait_for", missing).await.unwrap_err();
    assert_eq!(err.code(), "UI_WAIT_TIMEOUT");
}

#[tokio::test]
#[ignore = "Direct read-only desktop timings with the selected Antigravity HWND"]
async fn efficiency_round_trip() {
    desktop::enable_physical_coordinates();
    let hwnd = std::env::var("AB_TEST_AGY_HWND").unwrap();
    let pid = std::env::var("AB_TEST_AGY_PID")
        .unwrap()
        .parse::<u32>()
        .unwrap();
    let a = Arc::new(Agent::new(Workspaces::new(vec![]).unwrap(), true));
    let list = json!({"compact":true,"processName":"Antigravity","cacheMs":3000});
    let tree = json!({"windowHandle":hwnd,"expectedProcessId":pid,"compact":true,"maxDepth":12,"cacheMs":3000});
    let crop = json!({"x":20,"y":40,"width":800,"height":450,"compact":true});
    let mut previous = None;
    for mode in ["legacy", "cold", "repeat"] {
        let mut rounds = vec![];
        for _ in 0..5 {
            let mut w = list.clone();
            let mut t = tree.clone();
            let mut c = crop.clone();
            if mode == "legacy" {
                w = json!({});
                t = json!({"windowHandle":hwnd,"expectedProcessId":pid,"maxDepth":12});
                c = json!({});
            } else if mode == "cold" {
                w["refresh"] = json!(true);
                t["refresh"] = json!(true);
            } else {
                c["ifFrameHash"] = previous.clone().unwrap();
            }
            let start = Instant::now();
            let mut total = 0;
            let mut same = false;
            for (name, args) in [("window_list", w), ("ui_tree", t), ("screen_screenshot", c)] {
                let data = read(&a, name, args).await.unwrap();
                if name == "screen_screenshot" {
                    previous = Some(data["frameHash"].clone());
                    same = data["unchanged"] == true;
                }
                total += serde_json::to_vec(&crate::shared::success(data))
                    .unwrap()
                    .len();
            }
            rounds.push((start.elapsed().as_micros(), total, same));
        }
        rounds.sort();
        eprintln!("round={mode} p50={:?} (us,bytes,unchanged)", rounds[2]);
    }
}

#[tokio::test]
#[ignore = "Reads foreground only, never changes focus"]
async fn efficiency_window_dc() {
    desktop::enable_physical_coordinates();
    let a = Arc::new(Agent::new(Workspaces::new(vec![]).unwrap(), true));
    let list = read(&a, "window_list", json!({})).await.unwrap();
    let w = list["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["isForeground"] == true)
        .unwrap();
    let mut args = json!({"windowHandle":w["windowHandle"],"x":24,"y":40,"width":320,"height":160,"windowOnly":true});
    assert!(read(&a, "window_screenshot", args.clone()).await.is_err());
    args["expectedProcessId"] = json!(0);
    assert!(read(&a, "window_screenshot", args.clone()).await.is_err());
    args["expectedProcessId"] = w["processId"].clone();
    for strict in [false, true] {
        args["windowOnly"] = json!(strict);
        let mut times = vec![];
        for _ in 0..5 {
            let t = Instant::now();
            let data = read(&a, "window_screenshot", args.clone()).await.unwrap();
            if strict {
                assert!(matches!(
                    data["captureMethod"].as_str(),
                    Some("WindowDC" | "PrintWindow")
                ));
            } else {
                assert_eq!(data["captureMethod"], "ScreenBitBlt");
            }
            if times.is_empty() {
                eprintln!("capture method {}", data["captureMethod"]);
            }
            assert_eq!(data["bounds"]["width"], 320);
            let bytes = serde_json::to_vec(&crate::shared::success(data))
                .unwrap()
                .len();
            times.push((t.elapsed().as_micros(), bytes));
        }
        times.sort();
        eprintln!("windowOnly={strict} p50 (us,bytes) {:?}", times[2]);
    }
    args["compact"] = json!(true);
    let data = read(&a, "window_screenshot", args).await.unwrap();
    assert!(matches!(
        data["captureMethod"].as_str(),
        Some("WindowDC" | "PrintWindow")
    ));
    assert!(data["frameHash"].is_string());
}
