use super::*;
use crate::execution::NAME;

#[tokio::test]
async fn execution_preset_scope_and_cleanup() -> Result<()> {
    let issuer = Issuer::start().await?;
    let gateway = TestGateway::start(&issuer).await?;
    let owner = Mcp::open(
        &gateway,
        issuer.token_with(
            "owner",
            "original",
            json!({"scope":"files:read files:write dev:execute"}),
        )?,
    )
    .await?;
    let credential = "b".repeat(64);
    let id = gateway
        .pair(&owner, "execution fixture", &credential)
        .await?;
    let mut socket = gateway.agent(&id, &credential, json!([])).await?;
    let dir = gateway.store_dir.path();
    std::fs::write(dir.join(format!("{id}.desktop-only")), "")?;
    let marker = dir.join(format!("{id}.owner-dev"));
    std::fs::write(&marker, &id)?;
    let before = owner.list().await?;
    assert_eq!(before["tools"].as_array().unwrap().len(), 55);
    assert_eq!(
        owner.call(NAME, json!({})).await?["structuredContent"]["code"],
        "FORBIDDEN"
    );
    std::fs::write(dir.join("execution.dev"), "")?;
    let catalog = owner.list().await?;
    assert_eq!(catalog["tools"].as_array().unwrap().len(), 56);
    for name in DESKTOP_ONLY.iter().chain(OWNER_DEV) {
        assert_eq!(listed(&catalog, name), listed(&before, name), "{name}");
    }
    let limited = Mcp::open(
        &gateway,
        issuer.token_with("owner", "original", json!({"scope":"files:read"}))?,
    )
    .await?;
    let denied=limited.call(NAME,json!({"steps":[{"id":"write","tool":"fs_write","args":{"path":"C:/fixture","content":"x"}}]})).await?;
    assert_eq!(denied["structuredContent"]["code"], "FORBIDDEN", "{denied}");
    let denied=limited.call(NAME,json!({"requestConfirmation":true,"steps":[
        {"id":"read","tool":"fs_stat","args":{"path":"test"}},
        {"id":"blocked","tool":"powershell_exec","args":{"workingDirectory":"test","script":"echo test"},
        "when":{"ref":"read/exists","equals":false}}
    ]})).await?;
    assert_eq!(denied["structuredContent"]["code"],"FORBIDDEN","{denied}");
    let ui = json!({"uiSession":true,"steps":[{"id":"focus","tool":"window_focus","args":{"windowHandle":"0x123"}}]});
    assert_eq!(limited.call(NAME,ui.clone()).await?["structuredContent"]["code"],"FORBIDDEN");
    let (reply, worker) = tokio::join!(owner.call(NAME, ui), async {
        let mut previous = Value::Null;
        for code in ["UI_SESSION_BUSY","UI_CHANGED"] {
            let frame = next(&mut socket).await?;
            let cmd = &frame["arguments"][0];
            assert_eq!(cmd["grant"]["tools"],json!(["session_begin","session_end","window_focus"]));
            assert_ne!(cmd["commandId"],previous);
            previous=cmd["commandId"].clone();
            send(&mut socket,json!({"type":1,"target":"SubmitResult","arguments":[{
                "commandId":previous,"success":true,"failed":true,
                "data":{"code":code,"started":false}
            }]})).await?;
        }
        Ok::<_,anyhow::Error>(())
    });
    worker?;
    assert_eq!(reply?["structuredContent"]["code"],"UI_CHANGED");
    let plan = json!({"steps":[
        {"id":"devices","tool":"device_list"},
        {"id":"status","tool":"device_status"},
        {"id":"down","tool":"key_down","args":{"key":"F24","expectedForegroundWindowHandle":"0x1234"}},
        {"id":"read","tool":"fs_stat","args":{"path":"C:/fixture"}}
    ]});
    let (reply, worker) = tokio::join!(owner.call(NAME, plan), async {
        let frame = next(&mut socket).await?;
        let cmd = &frame["arguments"][0];
        assert_eq!(cmd["commandType"], crate::execution::COMMAND, "{frame}");
        assert_eq!(cmd["deviceId"], id);
        assert!(cmd.get("inputSession").is_none());
        assert_eq!(cmd["plan"]["steps"].as_array().unwrap().len(), 4);
        assert!(!cmd.to_string().contains("execution fixture"));
        std::fs::remove_file(marker)?;
        let cancel = next(&mut socket).await?;
        assert_eq!(cancel["target"], "CancelBatch", "{cancel}");
        assert_eq!(cancel["arguments"][0], cmd["commandId"]);
        Ok::<_, anyhow::Error>(())
    });
    worker?;
    let reply = reply?;
    assert_eq!(reply["structuredContent"]["code"], "FORBIDDEN", "{reply}");
    assert!(!reply.to_string().contains("inputSession"));
    Ok(())
}

#[tokio::test]
#[ignore = "manual end-to-end Shared device_status benchmark"]
async fn benchmark_device_status() -> Result<()> {
    let issuer = Issuer::start().await?;
    let gateway = TestGateway::start(&issuer).await?;
    let owner = Mcp::open(
        &gateway,
        issuer.token_with(
            "owner",
            "original",
            json!({"scope":"files:read files:write dev:execute"}),
        )?,
    )
    .await?;
    let credential = "b".repeat(64);
    let id = gateway.pair(&owner, "benchmark", &credential).await?;
    let _socket = gateway.agent(&id, &credential, json!([])).await?;
    let dir = gateway.store_dir.path();
    std::fs::write(dir.join(format!("{id}.desktop-only")), "")?;
    std::fs::write(dir.join(format!("{id}.owner-dev")), &id)?;
    std::fs::write(dir.join("execution.dev"), "")?;
    let plan = json!({"deviceId":id,"steps":(0..4).map(|i|json!({"id":format!("s{i}"),"tool":"device_status"})).collect::<Vec<_>>()});
    let mut samples = [vec![], vec![]];
    for i in 0..55 {
        for k in [i % 2, 1 - i % 2] {
            let t = Instant::now();
            if k == 0 {
                for _ in 0..4 {
                    let v = owner.call("device_status", json!({"deviceId":id})).await?;
                    assert_eq!(v["structuredContent"], json!({"deviceId":id,"online":true}));
                    assert_eq!(v["content"].as_array().unwrap().len(), 1);
                }
            } else {
                let v = owner.call(NAME, plan.clone()).await?;
                let reply = &v["structuredContent"];
                assert_eq!(reply["ok"], true, "{v}");
                assert_eq!(reply["images"], 0);
                assert_eq!(reply["steps"].as_array().unwrap().len(), 4);
                for step in reply["steps"].as_array().unwrap() {
                    assert_eq!(step["data"], json!({"deviceId":id,"online":true}));
                }
            }
            if i >= 5 {
                samples[k].push(t.elapsed().as_micros());
            }
        }
    }
    for (label, mut times) in ["single x4", "batch"].into_iter().zip(samples) {
        times.sort();
        println!(
            "HTTP OAuth device_status {label} n=50 p50={}us p95={}us images=0",
            times[24], times[47]
        );
    }
    Ok(())
}

struct Lab {
    _issuer: Issuer,
    gateway: TestGateway,
    owner: Arc<Mcp>,
    _workspace: tempfile::TempDir,
    path: std::path::PathBuf,
    agent: JoinHandle<Result<()>>,
}
impl Drop for Lab {
    fn drop(&mut self) {
        self.agent.abort();
    }
}
fn counts() -> [usize; 4] {
    crate::gateway::WIRE.with(|c| c.replace([0; 4]))
}
impl Lab {
    async fn start() -> Result<Self> {
        Self::build(false).await
    }
    async fn build(checkbox_lab: bool) -> Result<Self> {
        let issuer = Issuer::start().await?;
        let gateway = TestGateway::start(&issuer).await?;
        let owner = Arc::new(
            Mcp::open(
                &gateway,
                issuer.token_with(
                    "owner",
                    "original",
                    json!({"scope":"files:read files:write dev:execute"}),
                )?,
            )
            .await?,
        );
        let key = "c".repeat(64);
        let id = gateway
            .pair(&owner, "isolated execution benchmark", &key)
            .await?;
        let dir = gateway.store_dir.path();
        std::fs::write(dir.join(format!("{id}.desktop-only")), "")?;
        std::fs::write(dir.join(format!("{id}.owner-dev")), &id)?;
        let workspace = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))?;
        let path = workspace.path().join("fixture.txt");
        std::fs::write(&path, vec![b'x'; 4096])?;
        let work = crate::files::Workspaces::new(vec![crate::files::WorkspaceConfig {
            alias: "fixture".into(),
            path: workspace.path().into(),
            writable: true,
            description: None,
        }])?;
        let mut agent = crate::tools::Agent::new(work, checkbox_lab);
        agent.checkbox_lab = checkbox_lab;
        let agent = Arc::new(agent);
        let external = Arc::new(crate::external::Host::new(&Default::default(), &[]));
        let socket = gateway.socket(&id, &key).await?;
        let agent = tokio::spawn(async move {
            crate::gateway::session(socket, agent, external, &Default::default(), None, &id).await
        });
        timeout(Duration::from_secs(4), async {
            loop {
                let r = owner.call("device_status", json!({})).await?;
                if r["structuredContent"]["online"] == true {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        assert_eq!(owner.list().await?["tools"].as_array().unwrap().len(), 55);
        std::fs::write(dir.join("execution.dev"), "")?;
        counts();
        Ok(Self {
            _issuer: issuer,
            gateway,
            owner,
            _workspace: workspace,
            path,
            agent,
        })
    }
}
impl Mcp {
    async fn cancellable(&self, args: Value) -> Result<Value> {
        let response = self.post(json!({"jsonrpc":"2.0","method":"tools/call","id":"cf-pending","params":{"name":NAME,"arguments":args}})).await?.error_for_status()?.json::<Value>().await?;
        Ok(response["result"].clone())
    }
    async fn cancel_pending(&self) -> Result<Value> {
        let response = self.post(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"cf-pending"}})).await?;
        ensure!(
            response.status() == StatusCode::ACCEPTED,
            "Cancel HTTP {}",
            response.status()
        );
        Ok(json!({"accepted":true}))
    }
}
impl Lab {
    fn fixed(&self) -> [(String, Value); 2] {
        let a = json!({"path":self.path});
        let plan = json!({"steps":(0..4).map(|i|json!({"id":i.to_string(),"tool":"fs_stat","args":a})).collect::<Vec<_>>()});
        [("fs_stat".into(), a), (NAME.into(), plan)]
    }
}

#[tokio::test]
async fn real_one_roundtrip_refs_guard_timeout_cancel() -> Result<()> {
    let lab = Lab::start().await?;
    let p = &lab.path;
    let plan = json!({"steps":[
        {"id":"devices","tool":"device_list"},
        {"id":"stat","tool":"fs_stat","args":{"path":p}},
        {"id":"write","tool":"fs_write","args":{"path":p,"content":"once","expectedSha256":{"$ref":"stat/sha256"}},
        "wait":{"mode":"until","probe":{"tool":"fs_stat","args":{"path":p}},"pointer":"/size","equals":4}},
        {"id":"stale","tool":"fs_write","args":{"path":p,"content":"never","expectedSha256":{"$ref":"stat/sha256"}}}
    ]});
    let r = lab.owner.call(NAME, plan).await?;
    let data = &r["structuredContent"];
    assert_eq!(data["steps"][3]["error"]["code"], "HASH_MISMATCH", "{r}");
    assert_eq!(
        data["steps"][0]["data"][0]["name"],
        "isolated execution benchmark"
    );
    assert_eq!(data["calls"], 5);
    assert_eq!(counts(), [1, 1, 0, 0]);
    assert_eq!(std::fs::read_to_string(p)?, "once");
    let forbidden = lab
        .owner
        .call(NAME, json!({"steps":[{"id":"a","tool":"powershell_exec"}]}))
        .await?;
    assert_eq!(
        forbidden["structuredContent"]["code"],
        "CONFIRMATION_REQUIRED"
    );
    let read_only = Mcp::open(
        &lab.gateway,
        lab._issuer
            .token_with("owner", "original", json!({"scope":"files:read"}))?,
    )
    .await?;
    let denied = read_only
        .call(
            NAME,
            json!({"steps":[{"id":"read","tool":"fs_stat","args":{"path":p},
        "wait":{"mode":"until","probe":{"tool":"window_list"},"equals":true}}]}),
        )
        .await?;
    assert_eq!(denied["structuredContent"]["code"], "FORBIDDEN");
    assert_eq!(counts(), [0; 4]);
    let mut pending = json!({"timeoutMs":150,"steps":[
        {"id":"first","tool":"fs_stat","args":{"path":p},"wait":{"mode":"fixed","ms":700}},
        {"id":"later","tool":"fs_mkdir","args":{"path":p.with_extension("late")}}
    ]});
    let timed = lab.owner.call(NAME, pending.clone()).await?;
    assert_eq!(
        timed["structuredContent"]["code"], "BATCH_TIMEOUT",
        "{timed}"
    );
    sleep(Duration::from_millis(850)).await;
    let stats = counts();
    // The agent can hit its own absolute deadline before CancelBatch arrives.
    assert_eq!(&stats[..2], &[1, 1]);
    assert!(stats[2] <= 1);
    println!("timeout wire={stats:?}");
    assert!(!p.with_extension("late").exists());
    pending["timeoutMs"] = json!(3000);
    let (cancelled, signal) = tokio::join!(lab.owner.cancellable(pending.clone()), async {
        sleep(Duration::from_millis(100)).await;
        read_only.cancel_pending().await?;
        sleep(Duration::from_millis(120)).await;
        assert_eq!(crate::gateway::WIRE.with(|c| c.get()[2]), 0);
        lab.owner.cancel_pending().await
    });
    signal?;
    assert_eq!(cancelled?["structuredContent"]["code"], "COMMAND_CANCELLED");
    sleep(Duration::from_millis(780)).await;
    assert!(!p.with_extension("late").exists());
    assert_eq!(counts()[2], 1);
    let ok = lab.owner.call(NAME, pending.clone()).await?;
    assert_eq!(ok["structuredContent"]["ok"], true, "{ok}");
    assert!(counts()[3] >= 1);
    pending["steps"][1]["args"]["path"] = json!(p.with_extension("revoked"));
    let (reply, ()) = tokio::join!(lab.owner.call(NAME, pending), async {
        sleep(Duration::from_millis(180)).await;
        std::fs::remove_file(lab.gateway.store_dir.path().join("execution.dev")).unwrap();
    });
    assert_eq!(reply?["structuredContent"]["code"], "FORBIDDEN");
    sleep(Duration::from_millis(750)).await;
    assert!(!p.with_extension("revoked").exists());
    assert_eq!(counts(), [1, 1, 1, 0]);
    println!(
        "wire 1/1; guard mismatch=1; confirmation + probe denied before dispatch=2; timeout=1; revocation=1; late writes=0"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "manual OAuth HTTP + real agent benchmark"]
async fn benchmark_loopback() -> Result<()> {
    let lab = Lab::start().await?;
    let calls = lab.fixed();
    measure("loopback", 50, |k: usize| {
        let owner = &lab.owner;
        let (name, args) = &calls[k];
        async move { owner.call(name, args.clone()).await }
    })
    .await
}

async fn measure<F, Fut>(label: &str, n: usize, call: F) -> Result<()>
where
    F: Fn(usize) -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    let mut samples = [vec![], vec![]];
    let mut failures = [0, 0];
    let mut wire = [[0usize; 4]; 2];
    for i in 0..n + 3 {
        for k in [i % 2, 1 - i % 2] {
            counts();
            let t = Instant::now();
            let mut ok = true;
            for _ in 0..[4, 1][k] {
                let v = match call(k).await {
                    Ok(v) => v,
                    Err(e) => {
                        eprintln!("sample error {e}");
                        ok = false;
                        break;
                    }
                };
                let data = &v["structuredContent"];
                if k == 0 {
                    assert_eq!(data["size"], 4096, "{v}");
                } else {
                    assert_eq!(data["ok"], true, "{v}");
                    assert_eq!(data["images"], 0);
                    assert_eq!(data["calls"], 4);
                    for j in 0..4 {
                        assert_eq!(data["steps"][j]["data"]["size"], 4096)
                    }
                }
                assert_eq!(v["content"].as_array().unwrap().len(), 1);
            }
            let us = t.elapsed().as_micros();
            let c = counts();
            if !ok {
                failures[k] += 1;
                ensure!(failures[k] < 4, "Too many transport errors");
                continue;
            }
            assert_eq!(&c[..2], &[[4, 4], [1, 1]][k]);
            if i >= 3 {
                samples[k].push(us);
                for j in 0..4 {
                    wire[k][j] += c[j];
                }
            }
        }
    }
    for (k, mut times) in samples.into_iter().enumerate() {
        times.sort();
        println!(
            "{label} {} n={} p50={}us p95={}us wire={:?} images=0 errors={}",
            ["single", "batch"][k],
            times.len(),
            times[times.len().div_ceil(2) - 1],
            times[(times.len() * 95).div_ceil(100) - 1],
            wire[k],
            failures[k]
        );
    }
    Ok(())
}
mod cloudflare {
    include!("execution_cloudflare_tests.rs");
}

#[tokio::test]
async fn remote_client_confirm_one_use_exact_batch() -> Result<()> {
    let lab=Lab::start().await?;
    let dest=lab.path.with_extension("copy");
    let request=json!({"name":"execute","arguments":{"requestConfirmation":true,"steps":[
        {"id":"copy","tool":"fs_copy","args":{"path":lab.path,"destination":dest}}
    ]}});
    let old=lab.owner.rpc("tools/call",request.clone()).await?;
    assert_eq!(old["structuredContent"]["code"],"CONFIRMATION_UNSUPPORTED","{old}");
    let client=&lab.owner;
    let send=|mut params:Value|async move {
        params["_meta"]=json!({"io.modelcontextprotocol/protocolVersion":"2026-07-28",
          "io.modelcontextprotocol/clientInfo":{"name":"fixture","version":"1"},
          "io.modelcontextprotocol/clientCapabilities":{"elicitation":{"form":{}}}});
        let r=client.http.post(&client.url).bearer_auth(&client.token)
          .header(header::ACCEPT,"application/json, text/event-stream")
          .header("mcp-protocol-version","2026-07-28").header("mcp-method","tools/call")
          .header("mcp-name","execute")
          .json(&json!({"jsonrpc":"2.0","id":Uuid::new_v4().to_string(),"method":"tools/call","params":params}))
          .send().await.unwrap();
        r.json::<Value>().await.unwrap()
    };
    let result=send(request.clone()).await;
    assert_eq!(result["result"]["resultType"],"input_required","{result}");
    assert!(!dest.exists());
    let mut approved=request;
    approved["requestState"]=result["result"]["requestState"].clone();
    approved["inputResponses"]=json!({"batch":{"action":"accept","content":{"approve":true}}});
    let mut altered=approved.clone();
    altered["arguments"]["steps"][0]["args"]["overwrite"]=json!(true);
    assert_eq!(send(altered).await["result"]["structuredContent"]["code"],"CONFIRMATION_DENIED");
    assert!(!dest.exists());
    let r=send(approved.clone()).await;
    assert_eq!(r["result"]["structuredContent"]["ok"],true,"{r}");
    assert_eq!(std::fs::read(&dest)?,std::fs::read(&lab.path)?);
    assert_eq!(send(approved).await["result"]["structuredContent"]["code"],"CONFIRMATION_DENIED");
    Ok(())
}
