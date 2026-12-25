use super::*;
use crate::files::{WorkspaceConfig, Workspaces};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

fn fixture() -> (tempfile::TempDir, Arc<Agent>, std::path::PathBuf) {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("fixture.txt");
    std::fs::write(&path, "v1").unwrap();
    let agent = Agent::new(
        Workspaces::new(vec![WorkspaceConfig {
            alias: "test".into(),
            path: dir.path().to_owned(),
            writable: true,
            description: None,
        }])
        .unwrap(),
        false,
    );
    (dir, Arc::new(agent), path)
}
fn args(v: Value) -> Args {
    v.as_object().unwrap().clone()
}
fn data(r: Reply) -> Value {
    r.structured_content.unwrap()
}
#[tokio::test]
async fn ordered_refs_branches_and_guarded_partial_failure() {
    let (_dir, a, path) = fixture();
    let plan = json!({"steps":[
        {"id":"read","tool":"fs_read","args":{"path":path}},
        {"id":"edit","tool":"fs_write","args":{"path":path,"content":"v2","expectedSha256":{"$ref":"read/sha256"}},"when":{"ref":"read/content","equals":"v1"}},
        {"id":"else","tool":"fs_read","args":{"path":"never"},"when":{"ref":"read/content","equals":"v1","not":true}},
        {"id":"stale","tool":"fs_write","args":{"path":path,"content":"v3","expectedSha256":{"$ref":"read/sha256"}}},
        {"id":"later","tool":"fs_read","args":{"path":path}}
    ]});
    let v = data(local(&a, args(plan), None).await);
    assert_eq!(v["steps"][3]["error"]["code"], "HASH_MISMATCH", "{v}");
    assert_eq!(v["steps"][2]["status"], "skipped");
    assert_eq!(v["calls"], 3);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "v2");
}
#[tokio::test]
async fn no_forged_session_confirmation_or_parallel_write() {
    let (_dir, a, path) = fixture();
    for step in [
        json!({"tool":"powershell_exec","confirmed":true}),
        json!({"tool":"fs_delete","args":{"path":path}}),
        json!({"tool":"execute"}),
        json!({"tool":"window_focus","args":{"inputSession":"x"}}),
        json!({"tool":"fs_stat","args":{"deviceId":"x"}}),
        json!({"tool":"fs_write","parallel":true}),
        json!({"tool":"fs_stat","parallel":true,"args":{"path":{"$ref":"a/path"}}}),
        json!({"tool":"fs_stat","wait":{"mode":"until","probe":{"tool":"screen_click"},"equals":true}}),
    ] {
        let mut step = step;
        step["id"] = json!("b");
        let r = local(&a, args(json!({"steps":[step]})), None).await;
        assert_eq!(r.is_error, Some(true));
        assert!(data(r)["code"].is_string());
    }
    assert!(path.exists());
}
#[tokio::test]
async fn adaptive_fast_slow_and_stable() {
    let (_dir, a, path) = fixture();
    for (mode, delay) in [("until", 0), ("event", 110), ("auto", 50), ("stable", 0)] {
        let dest = path.with_extension(mode);
        let plan = json!({"steps":[{"id":"read","tool":"fs_stat","args":{"path":path},
            "wait":{"mode":mode,"probe":{"tool":"fs_stat","args":{"path":dest}},"pointer":"/exists","equals":true}}]});
        if delay == 0 {
            std::fs::write(&dest, "ok").unwrap();
        }
        let (reply, _) = tokio::join!(local(&a, args(plan), None), async {
            if delay > 0 {
                sleep(Duration::from_millis(delay)).await;
                std::fs::write(dest, "ok").unwrap();
            }
        });
        let v = data(reply);
        assert_eq!(v["ok"], true, "{v}");
        let probes = v["steps"][0]["probes"].as_u64().unwrap();
        if mode == "until" {
            assert_eq!(probes, 1)
        } else {
            assert!((2..12).contains(&probes), "{v}")
        }
        if mode == "stable" {
            assert!(v["elapsedMs"].as_u64().unwrap() >= 150)
        }
    }
}
#[tokio::test]
async fn deadlines_never_replay_action() {
    for (batch, step, code) in [(2000, 35, "STEP_TIMEOUT"), (35, 2000, "BATCH_TIMEOUT")] {
        let writes = AtomicUsize::new(0);
        let plan = json!({"timeoutMs":batch,"steps":[{"id":"click","tool":"window_click","timeoutMs":step,
            "wait":{"mode":"until","probe":{"tool":"window_list"},"pointer":"/ready","equals":true}}]});
        let v = data(
            run(args(plan), "timeout", None, None, |name, _| {
                if name == "window_click" {
                    writes.fetch_add(1, SeqCst);
                }
                async { Reply::structured(json!({"ready":false})) }
            })
            .await,
        );
        assert_eq!(v["steps"][0]["error"]["code"], code, "{v}");
        assert_eq!(v["steps"][0]["data"]["ready"], false);
        assert_eq!(writes.load(SeqCst), 1);
    }
}
#[tokio::test]
async fn input_lane_survives_wait_and_releases_on_drop() {
    let plan = json!({"steps":[{"id":"down","tool":"key_down","wait":{"mode":"fixed","ms":5000}}]});
    let mut task = Box::pin(run(args(plan), "A", None, None, |_, _| async {
        Reply::structured(json!({}))
    }));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut task)
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(20), lane("A"))
            .await
            .is_err()
    );
    let _other = tokio::time::timeout(Duration::from_millis(50), lane("B"))
        .await
        .unwrap();
    drop(task);
    let _next = tokio::time::timeout(Duration::from_millis(50), lane("A"))
        .await
        .unwrap();
}

#[tokio::test]
async fn parallel_reads_overlap_and_keep_order() {
    let barrier = tokio::sync::Barrier::new(2);
    let v = data(
        run(
            args(json!({"steps":[
                {"id":"a","tool":"fs_stat","parallel":true,"timeoutMs":500},
                {"id":"b","tool":"fs_list","parallel":true,"timeoutMs":500}
            ]})),
            "parallel",
            None,
            None,
            |name, _| {
                let barrier = &barrier;
                async move {
                    barrier.wait().await;
                    if name == "fs_stat" {
                        sleep(Duration::from_millis(5)).await;
                    }
                    Reply::structured(json!({"name":name}))
                }
            },
        )
        .await,
    );
    assert_eq!(v["steps"][0]["data"]["name"], "fs_stat", "{v}");
    assert_eq!(v["steps"][1]["data"]["name"], "fs_list");
}

#[tokio::test]
async fn capture_only_explicit_and_final() {
    let reply = run(
        args(json!({"steps":[
            {"id":"a","tool":"window_focus"},
            {"id":"b","tool":"window_focus","args":{"autoScreenshot":"window"}},
            {"id":"c","tool":"window_focus"}
        ]})),
        "feedback",
        None,
        None,
        |_, args| async move {
            let mode = args
                .get("autoScreenshot")
                .cloned()
                .unwrap_or(json!("default"));
            let mut data = json!({"mode":mode,"inputSession":"private"});
            if mode != "off" {
                data["pngBase64"] = json!("AA==");
            }
            crate::shared::success(data)
        },
    )
    .await;
    assert_eq!(reply.content.len(), 3);
    let v = data(reply);
    assert_eq!(v["steps"][0]["data"]["mode"], "off");
    assert_eq!(v["steps"][1]["data"]["mode"], "window");
    assert_eq!(v["steps"][2]["data"]["mode"], "default");
    assert_eq!(v["images"], 2);
    assert!(!v.to_string().contains("private"));
}

#[tokio::test]
#[ignore = "manual direct executor benchmark"]
async fn benchmark_direct() {
    let (_dir, a, path) = fixture();
    std::fs::write(&path, vec![b'x'; 4096]).unwrap();
    let tool = TOOLS.iter().find(|t| t.name == "fs_stat").unwrap();
    let single = json!({"path":path}).to_string();
    let plan=json!({"steps":(0..4).map(|i|json!({"id":format!("s{i}"),"tool":"fs_stat","args":{"path":path}})).collect::<Vec<_>>()}).to_string();
    let mut samples = [vec![], vec![]];
    for i in 0..110 {
        for k in [i % 2, 1 - i % 2] {
            let t = Instant::now();
            if k == 0 {
                for _ in 0..4 {
                    let args: Args = serde_json::from_str(&single).unwrap();
                    tool.validate_local(&args).unwrap();
                    let v = a.execute(tool, Value::Object(args)).await.unwrap();
                    assert_eq!(v["size"], 4096);
                    std::hint::black_box(serde_json::to_vec(&crate::shared::success(v)).unwrap());
                }
            } else {
                let reply = local(&a, serde_json::from_str(&plan).unwrap(), None).await;
                assert_eq!(reply.structured_content.as_ref().unwrap()["ok"], true);
                assert_eq!(reply.content.len(), 1);
                std::hint::black_box(serde_json::to_vec(&reply).unwrap());
            }
            if i >= 10 {
                samples[k].push(t.elapsed().as_micros());
            }
        }
    }
    for (label, mut times) in ["single x4", "batch"].into_iter().zip(samples) {
        times.sort();
        println!(
            "direct 4x fs_stat 4096B {label} n=100 p50={}us p95={}us images=0",
            times[49], times[94]
        );
    }
}

#[tokio::test]
async fn invalid_refs_limits_and_desktop_grant() {
    let (_dir, a, path) = fixture();
    for (plan, code) in [
        (
            json!({"steps":[{"id":"a","tool":"fs_stat","args":{"path":{"$ref":"future/path"}}}]}),
            "INVALID_REFERENCE",
        ),
        (
            json!({"steps":[{"id":"a","tool":"window_focus","args":{"windowHandle":"0x123"}}]}),
            "ACCESS_DENIED",
        ),
        (
            json!({"steps":[{"id":"a","tool":"fs_stat","args":{"path":path,"inputOwner":"fake"}}]}),
            "INVALID_REQUEST",
        ),
        (
            json!({"steps":[{"id":"a","tool":"fs_stat","args":{"path":"x".repeat(INPUT)}}]}),
            "INVALID_REQUEST",
        ),
        (
            json!({"steps":(0..33).map(|i|json!({"id":i.to_string(),"tool":"fs_stat","args":{"path":path}})).collect::<Vec<_>>()}),
            "INVALID_REQUEST",
        ),
    ] {
        let v = data(local(&a, args(plan), None).await);
        assert_eq!(
            v.get("code").unwrap_or(&v["steps"][0]["error"]["code"]),
            code,
            "{v}"
        );
    }
}

#[test]
fn preset_confirmation_matches_single_tool_policy() {
    for t in TOOLS
        .iter()
        .filter(|t| crate::shared::preset_allows(t.name, true))
    {
        let control = matches!(t.name, "session_begin" | "session_end");
        assert_eq!(check(t.name, &Args::new()).is_err(), control, "{}", t.name);
        if desktop::sessions::tracked(t.name) {
            let mut args = Args::new();
            args.insert("uiSession".into(), json!("foreign"));
            assert!(check(t.name, &args).is_err());
        }
        assert_eq!(
            approval::required(t.name),
            t.description.contains("Ask the user"),
            "{}",
            t.name
        );
    }
}

#[tokio::test]
async fn completion_event_wakes_without_intermediate_polls() {
    let w:Wait=serde_json::from_value(json!({"mode":"auto","probe":{"tool":"powershell_status","args":{"sessionId":"job"}},"pointer":"/state","equals":"completed"})).unwrap();
    let (tx, rx) = tokio::sync::watch::channel(false);
    let mut out = Outcome::default();
    let outputs = Outputs::new();
    let probe = |_: String, _: Args| {
        let done = *tx.borrow();
        async move { Reply::structured(json!({"state":if done{"completed"}else{"running"}})) }
    };
    let (res, _) = tokio::join!(
        wait(
            &w,
            &outputs,
            |id| {
                assert_eq!(id, "job");
                Some(rx)
            },
            &probe,
            &mut out
        ),
        async {
            sleep(Duration::from_millis(90)).await;
            tx.send_replace(true);
        }
    );
    res.unwrap();
    assert_eq!(out.probes, 2);
}

#[tokio::test]
async fn concurrent_batches_do_not_interleave_input() {
    let seen = Mutex::new(Vec::new());
    let plan = |tag: &str| {
        args(json!({"steps":[
            {"id":"one","tool":"window_focus","args":{"windowHandle":tag},"wait":{"mode":"fixed","ms":25}},
            {"id":"two","tool":"window_focus","args":{"windowHandle":tag}}
        ]}))
    };
    let dispatch = |_: String, a: Args| {
        seen.lock()
            .unwrap()
            .push(a["windowHandle"].as_str().unwrap().to_string());
        async { Reply::structured(json!({})) }
    };
    let (a, b) = tokio::join!(
        run(plan("a"), "device", None, None, dispatch),
        run(plan("b"), "device", None, None, dispatch)
    );
    assert_eq!(data(a)["ok"], true);
    assert_eq!(data(b)["ok"], true);
    let seen = seen.into_inner().unwrap();
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[0], seen[1]);
    assert_eq!(seen[2], seen[3]);
    assert_ne!(seen[0], seen[2]);
}

pub(crate) fn desktop_bench(window: &str, x: i32, y: i32, checked: impl Fn() -> isize) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let agent = Arc::new(Agent::new(Workspaces::new(vec![]).unwrap(), true));
    let t = TOOLS.iter().find(|t| t.name == "screen_click").unwrap();
    let click = json!({"expectedForegroundWindowHandle":window,"expectedProcessId":std::process::id(),
        "expectedWindowTitle":"AgentBridge physical click test","x":x,"y":y});
    let plan = json!({"steps":(0..3).map(|i|{
        let mut a=click.clone();
        if i==2{a["autoScreenshot"]=json!("window")}
        json!({"id":format!("s{i}"),"tool":t.name,"args":a})
    }).collect::<Vec<_>>()});
    let mut invalid = click.clone();
    invalid["expectedProcessId"] = json!(std::process::id() + 1);
    invalid["autoScreenshot"] = json!("off");
    let before = checked();
    let denied=data(rt.block_on(local(&agent,args(json!({"steps":[
        {"id":"deny","tool":"screen_click","args":invalid},{"id":"later","tool":"screen_click","args":click}
    ]})),None)));
    assert_eq!(
        denied["steps"][0]["error"]["code"],
        "SCREEN_FOREGROUND_MISMATCH"
    );
    assert_eq!(denied["calls"], 1);
    assert_eq!(checked(), before);
    let mut times = [vec![], vec![], vec![]];
    let mut sizes = [0; 3];
    for i in 0..22 {
        for k in [i % 3, (i + 1) % 3, (i + 2) % 3] {
            let old = checked();
            let start = Instant::now();
            let mut bytes = 0;
            let mut images = 0;
            if k == 2 {
                let reply = rt.block_on(local(&agent, args(plan.clone()), None));
                let r = reply.structured_content.as_ref().unwrap();
                assert_eq!(r["ok"], true, "{r}");
                assert_eq!(r["calls"], 3);
                for c in &reply.content {
                    if let ContentBlock::Image(img) = c {
                        assert!(img.data.starts_with("iVBOR"));
                        images += 1;
                    }
                }
                bytes = serde_json::to_vec(&reply).unwrap().len();
            } else {
                for j in 0..3 {
                    let mut a = click.clone();
                    a["autoScreenshot"] = json!(if k == 0 || j == 2 { "window" } else { "off" });
                    t.validate_local(a.as_object().unwrap()).unwrap();
                    let v = rt
                        .block_on(agent.execute_granted(
                            t,
                            a,
                            agent.input.owner(),
                            Some(desktop::feedback::Permit {
                                expiry: u64::MAX,
                                screen: false,
                            }),
                        ))
                        .unwrap();
                    if let Some(img) = v["pngBase64"].as_str() {
                        assert!(img.starts_with("iVBOR"));
                        images += 1
                    }
                    bytes += serde_json::to_vec(&crate::shared::success(v))
                        .unwrap()
                        .len();
                }
            }
            let elapsed = start.elapsed().as_micros();
            assert_eq!(images, if k == 0 { 3 } else { 1 });
            let settle = Instant::now();
            while checked() == old && settle.elapsed() < Duration::from_millis(500) {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_ne!(old, checked(), "Expected three checkbox toggles");
            if i >= 2 {
                times[k].push(elapsed);
                sizes[k] += bytes;
            }
        }
    }
    for (k, mut samples) in times.into_iter().enumerate() {
        samples.sort();
        println!(
            "Win32 {} 3 clicks n=20 p50={}us p95={}us images={} avgBytes={} errors=0",
            ["single-all", "single-last", "batch"][k],
            samples[9],
            samples[18],
            if k == 0 { 3 } else { 1 },
            sizes[k] / 20
        );
    }
}

#[tokio::test]
async fn remote_envelope_denies_missing_probe_grant_and_stale_lease() {
    let (_dir, agent, p) = fixture();
    let dest = p.with_extension("denied");
    let mut command = json!({"commandId":"fixture","deviceId":"lab",
        "plan":{"steps":[{"id":"new","tool":"fs_mkdir","args":{"path":dest},
        "wait":{"mode":"until","probe":{"tool":"fs_stat","args":{"path":p}},"pointer":"/exists","equals":true}}]},
        "grant":{"expiry":jsonwebtoken::get_current_timestamp()+10,"deadline_ms":now_ms()+5000,"tools":["fs_mkdir"],"capture":false,"screen":false}
    });
    let (tx, rx) = tokio::sync::watch::channel(Instant::now() + Duration::from_secs(2));
    let denied = remote(agent.clone(), command.clone(), false, rx.clone()).await;
    assert_eq!(denied["error"]["code"], "FORBIDDEN");
    command["grant"]["tools"] = json!(["fs_mkdir", "fs_stat"]);
    let mut late = command.clone();
    late["grant"]["deadline_ms"] = json!(now_ms() - 1);
    assert_eq!(
        remote(agent.clone(), late, false, rx.clone()).await["error"]["code"],
        "BATCH_TIMEOUT"
    );
    drop(tx);
    assert_eq!(
        remote(agent, command, false, rx).await["error"]["code"],
        "COMMAND_CANCELLED"
    );
    assert!(!dest.exists())
}

#[tokio::test]
async fn batch_review_denies_before_first_step_and_never_reuses_approval() {
    let (dir, agent, path) = fixture();
    let copy = dir.path().join("temp-copy");
    let moved = dir.path().join("temp-moved");
    let sub = dir.path().join("folder");
    let plan = args(json!({"requestConfirmation":true,"steps":[
        {"id":"first","tool":"fs_mkdir","args":{"path":sub}},
        {"id":"copy","tool":"fs_copy","args":{"path":path,"destination":copy}},
        {"id":"move","tool":"fs_move","args":{"path":copy,"destination":moved}},
        {"id":"delete","tool":"fs_delete","args":{"path":moved}},
        {"id":"remove","tool":"fs_rmdir","args":{"path":sub}}
    ]}));
    let n = Arc::new(AtomicUsize::new(0));
    let counter = n.clone();
    let decide = move |message: &str| {
        assert!(message.contains("fs_delete") && message.contains("fs_mkdir"));
        counter.fetch_add(1, SeqCst) == 1
    };
    approval::TEST_REVIEW
        .scope(Box::new(decide), async {
            let rejected = data(local(&agent, plan.clone(), None).await);
            assert_eq!(rejected["code"], "CONFIRMATION_DENIED");
            assert!(!sub.exists() && !copy.exists());
            let result = data(local(&agent, plan.clone(), None).await);
            assert_eq!(result["ok"], true, "{result}");
            assert_eq!(result["calls"], 5);
            assert!(!sub.exists() && !copy.exists() && !moved.exists() && path.exists());
            let rejected = data(local(&agent, plan, None).await);
            assert_eq!(rejected["code"], "CONFIRMATION_DENIED");
        })
        .await;
    assert_eq!(n.load(SeqCst), 3);
}

#[tokio::test]
async fn batch_review_checks_guards_and_real_powershell() {
    let (dir, agent, path) = fixture();
    let plan = args(json!({"requestConfirmation":true,"steps":[
        {"id":"ps","tool":"powershell_exec","args":{"workingDirectory":dir.path(),"script":"[Console]::WriteLine('fixture-ok')"}},
        {"id":"stale","tool":"fs_delete","args":{"path":path,"expectedSha256":crate::tools::sha256(b"wrong")}}
    ]}));
    let v = data(
        approval::TEST_REVIEW
            .scope(
                Box::new(|m| m.contains("fixture-ok")),
                local(&agent, plan, None),
            )
            .await,
    );
    assert_eq!(
        v["steps"][0]["data"]["stdout"]
            .as_str()
            .unwrap_or("")
            .trim(),
        "fixture-ok",
        "{v}"
    );
    assert_eq!(v["steps"][1]["error"]["code"], "HASH_MISMATCH", "{v}");
    assert!(path.exists());
}

#[tokio::test]
async fn batch_review_rejects_stale_or_missing_remote_grant() {
    let (_dir, agent, path) = fixture();
    let plan = json!({"requestConfirmation":true,"steps":[{"id":"del","tool":"fs_delete","args":{"path":path}}]});
    let mut cmd = json!({"commandId":"test","deviceId":"lab","plan":plan,
        "grant":{"expiry":jsonwebtoken::get_current_timestamp()+30,"deadline_ms":now_ms()+5000,"tools":[],"capture":false,"screen":false}});
    let (tx, rx) = tokio::sync::watch::channel(Instant::now() + Duration::from_secs(3));
    let denied = remote(agent.clone(), cmd.clone(), false, rx.clone()).await;
    assert_eq!(denied["error"]["code"], "FORBIDDEN");
    cmd["grant"]["tools"] = json!(["fs_delete"]);
    let unapproved = remote(agent.clone(), cmd.clone(), false, rx.clone()).await;
    assert_eq!(unapproved["error"]["code"], "CONFIRMATION_REQUIRED");
    cmd["grant"]["approved_plan"] = json!(approval::digest(cmd["plan"].as_object().unwrap()));
    let mut altered = cmd.clone();
    altered["plan"]["steps"][0]["args"]["missingOk"] = json!(true);
    let denied = remote(agent.clone(), altered, false, rx.clone()).await;
    assert_eq!(denied["error"]["code"], "CONFIRMATION_REQUIRED");
    tx.send(Instant::now()).unwrap();
    let reply = remote(agent, cmd, false, rx).await;
    assert_eq!(reply["error"]["code"], "FORBIDDEN");
    assert!(path.exists());
}

#[test]
fn batch_review_accepts_literal_actions_and_rejects_unsafe_shapes() {
    for (name, a) in [
        (
            "powershell_exec",
            json!({"workingDirectory":"temp","script":"echo ok"}),
        ),
        (
            "powershell_exec_visible",
            json!({"workingDirectory":"temp","script":"echo ok"}),
        ),
        (
            "powershell_start",
            json!({"workingDirectory":"temp","script":"echo ok"}),
        ),
        ("clipboard_read", json!({})),
        (
            "clipboard_write",
            json!({"text":"test","expectedSequence":2}),
        ),
        ("fs_delete", json!({"path":"temp"})),
        ("fs_rmdir", json!({"path":"temp"})),
        ("fs_copy", json!({"path":"temp","destination":"other"})),
        ("fs_move", json!({"path":"temp","destination":"other"})),
    ] {
        let mut p = json!({"steps":[{"id":"a","tool":name,"args":a}]});
        assert_eq!(
            parse_plan(p.as_object().unwrap()).err().unwrap()["code"],
            "CONFIRMATION_REQUIRED"
        );
        p["requestConfirmation"] = json!(true);
        assert!(parse_plan(p.as_object().unwrap()).is_ok(), "{name}");
        p["steps"][0]["parallel"] = json!(true);
        assert!(parse_plan(p.as_object().unwrap()).is_err());
    }
    for bad in [
        json!({"tool":"powershell_exec","args":{"workingDirectory":"x","script":{"$ref":"r/text"}}}),
        json!({"tool":"fs_delete","args":{"path":"x","confirmed":true}}),
        json!({"tool":"fs_delete","args":{"path":"x".repeat(2500)}}),
        json!({"tool":"device_list"}),
        json!({"tool":"ui_click","parallel":true,"args":{"windowHandle":"0x1"}}),
        json!({"tool":"mouse_move","parallel":true}),
        json!({"tool":"ui_hotkey","parallel":true}),
    ] {
        let mut p = json!({"requestConfirmation":true,"steps":[bad]});
        p["steps"][0]["id"] = json!("x");
        assert!(parse_plan(p.as_object().unwrap()).is_err());
    }
}
#[tokio::test]
async fn parallel_more_file_reads_keep_order_and_limit() {
    let (dir, agent, path) = fixture();
    let mut p = json!({"steps":[
        {"id":"a","parallel":true,"tool":"fs_tree","args":{"path":dir.path()}},
        {"id":"b","parallel":true,"tool":"fs_search","args":{"path":dir.path(),"query":"v1"}},
        {"id":"c","parallel":true,"tool":"fs_search_context","args":{"path":dir.path(),"query":"v1"}},
        {"id":"d","parallel":true,"tool":"fs_batch_read","args":{"paths":[path]}}
    ]});
    let v = data(local(&agent, args(p.clone()), None).await);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["steps"][3]["id"], "d");
    p["steps"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"fifth","parallel":true,"tool":"fs_stat","args":{"path":path}}));
    assert!(parse_plan(p.as_object().unwrap()).is_err());
}

#[tokio::test]
async fn batch_review_background_session_only_allows_safe_followups() {
    let (dir, agent, path) = fixture();
    let mut p = json!({"requestConfirmation":true,"steps":[
        {"id":"job","tool":"powershell_start","args":{"workingDirectory":dir.path(),"script":"Start-Sleep -Seconds 3"}},
        {"id":"cancel","tool":"powershell_cancel","args":{"sessionId":{"$ref":"job/sessionId"}}}
    ]});
    let v = data(
        approval::TEST_REVIEW
            .scope(Box::new(|_| true), local(&agent, args(p.clone()), None))
            .await,
    );
    assert_eq!(v["ok"], true, "{v}");
    p["steps"][1]["args"]["sessionId"] = json!({"$ref":"job/state"});
    assert!(parse_plan(p.as_object().unwrap()).is_err());
    p["steps"][1] = json!({"id":"write","tool":"fs_delete","args":{"path":path}});
    assert!(parse_plan(p.as_object().unwrap()).is_err());
}

#[test]
fn managed_session_grants_and_validation() {
    let action = json!({"id":"f","tool":"window_focus","args":{"windowHandle":"0x123"}});
    let mut a = args(json!({"uiSession":true,"steps":[action]}));
    let r = inspect(&a).unwrap();
    assert!(r.input);
    assert_eq!(
        r.names.into_iter().collect::<Vec<_>>(),
        ["session_begin", "session_end", "window_focus"]
    );
    for extra in [
        json!({"id":"i","tool":"key_down"}),
        json!({"id":"i","tool":"fs_write"}),
        json!({"id":"i","tool":"session_end"}),
        json!({"id":"i","tool":"ui_find","parallel":true}),
        json!({"id":"i","tool":"mouse_move","args":{"uiSession":"foreign"}}),
    ] {
        a.insert("steps".into(), json!([action, extra]));
        assert!(inspect(&a).is_err());
    }
    a.insert("steps".into(), json!([action]));
    a.insert("timeoutMs".into(), json!(55001));
    assert!(inspect(&a).is_err());
}
#[tokio::test]
async fn managed_session_stops_and_restores_without_replay() {
    for mode in ["busy", "changed", "drift", "ok"] {
        let p = args(
            json!({"uiSession":true,"steps":[{"id":"f","tool":"window_focus"},{"id":"m","tool":"mouse_move"}]}),
        );
        let log = Mutex::new(Vec::new());
        let reply = run(p, "managed-test", None, None, |name, a| {
            log.lock().unwrap().push(name.clone());
            std::future::ready(match name.as_str() {
                "session_begin" if mode == "busy" => {
                    Reply::structured_error(err("UI_SESSION_BUSY", "busy"))
                }
                "session_begin" => Reply::structured(json!({"uiSession":"private-capability"})),
                "session_end" => {
                    assert_eq!(a["uiSession"], "private-capability");
                    assert_eq!(a["restore"], "full");
                    Reply::structured(json!({"snapshotMatched":mode=="ok"}))
                }
                _ => {
                    assert_eq!(a["uiSession"], "private-capability");
                    if mode == "changed" {
                        Reply::structured_error(err("UI_CHANGED", "busy"))
                    } else {
                        Reply::structured(json!({}))
                    }
                }
            })
        })
        .await;
        let result = data(reply);
        assert!(!result.to_string().contains("private-capability"));
        let log = log.into_inner().unwrap();
        match mode {
            "busy" => {
                assert_eq!(log, ["session_begin"]);
                assert_eq!(result["started"], false);
                assert_eq!(result["retryAfterMs"], 500);
            }
            "changed" => {
                assert_eq!(log, ["session_begin", "window_focus", "session_end"]);
                assert_eq!(result["steps"][0]["error"]["code"], "UI_CHANGED");
            }
            _ => {
                assert_eq!(
                    log,
                    ["session_begin", "window_focus", "mouse_move", "session_end"]
                );
                assert_eq!(result["ok"], mode == "ok");
            }
        }
    }
}
