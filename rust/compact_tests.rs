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
