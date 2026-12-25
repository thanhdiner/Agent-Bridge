// Deliberately expose only fixed synthetic requests. Never route public
// input, user paths, tokens, desktop actions or arbitrary MCP to the lab.
use super::*;
use std::process::Stdio;

#[tokio::test]
#[ignore = "opt-in isolated Cloudflare Quick Tunnel"]
async fn benchmark_cloudflare() -> Result<()> {
    ensure!(
        cfg!(debug_assertions) && std::env::var("AGENTBRIDGE_CF_SYNTHETIC").as_deref() == Ok("1"),
        "Explicit dev opt-in required"
    );
    let lab = Lab::build(true).await?;
    let args =
        json!({"x":8,"y":12,"expectedForegroundWindowHandle":"0x123","autoScreenshot":"window"});
    let probe = lab.owner.call("screen_click", args.clone()).await?;
    assert_eq!(
        probe["structuredContent"]["clicked"], true,
        "{}",
        probe["structuredContent"]
    );
    assert!(
        probe["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["type"] == "image")
    );
    counts();
    let mut first = args.clone();
    first.as_object_mut().unwrap().remove("autoScreenshot");
    let batch = json!({"steps":[{"id":"a","tool":"screen_click","args":first},{"id":"b","tool":"screen_click","args":first},{"id":"c","tool":"screen_click","args":args}]});
    let mut slow = json!({"timeoutMs":150,"steps":[{"id":"a","tool":"screen_click","args":first,"wait":{"mode":"fixed","ms":1000}},{"id":"late","tool":"fs_mkdir","args":{"path":lab.path.with_extension("late")}}]});
    let timed = slow.clone();
    slow["timeoutMs"] = json!(4000);
    let fixed = [
        ("screen_click", args),
        (NAME, batch),
        (NAME, timed),
        (NAME, slow.clone()),
        (NAME, slow),
        ("cancel", Value::Null),
    ];
    let nonce = Uuid::new_v4().simple().to_string();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let target = format!("http://{}", listener.local_addr()?);
    let mut routes = Router::new();
    for (i, (name, args)) in fixed.into_iter().enumerate() {
        let owner = lab.owner.clone();
        routes = routes.route(
            &format!("/{nonce}/{i}"),
            post(move || async move {
                let result = match i {
                    4 => owner.cancellable(args).await,
                    5 => owner.cancel_pending().await,
                    _ => owner.call(name, args).await,
                }
                .map_err(|_| StatusCode::BAD_GATEWAY)?;
                Ok::<_, StatusCode>(Json(result))
            }),
        );
    }
    let _proxy = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let dir = tempfile::tempdir()?;
    let config = dir.path().join("empty.yml");
    std::fs::write(&config, "{}\n")?;
    let log = dir.path().join("quick.log");
    let mut child = tokio::process::Command::new("cloudflared")
        .current_dir(dir.path())
        .env("USERPROFILE", dir.path())
        .env("HOME", dir.path())
        .args(["tunnel", "--config"])
        .arg(&config)
        .args(["--no-autoupdate", "--protocol", "http2", "--url", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log)?)
        .creation_flags(0x08000000)
        .kill_on_drop(true)
        .spawn()?;
    let run = async {
        let re = regex::Regex::new(r"https://[a-z0-9-]+\.trycloudflare\.com")?;
        let url = timeout(Duration::from_secs(55), async {
            loop {
                let text = std::fs::read_to_string(&log)?;
                if let Some(url) = re.find(&text)
                    && text.contains("Registered tunnel connection")
                {
                    break Ok::<_, anyhow::Error>(url.as_str().to_string());
                }
                if let Some(status) = child.try_wait()? {
                    anyhow::bail!("Quick tunnel exited {status}")
                }
                sleep(Duration::from_millis(250)).await;
            }
        })
        .await??;
        // The hostname can be registered before its DNS record is visible.
        // Avoid populating the system negative cache during provisioning.
        let host = url.strip_prefix("https://").context("Missing HTTPS")?;
        let resolver = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()?;
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(8));
        sleep(Duration::from_secs(8)).await;
        for i in 0..10 {
            let dns = [
                "https://cloudflare-dns.com/dns-query",
                "https://dns.google/resolve",
            ][i % 2];
            if let Ok(res) = resolver
                .get(format!("{dns}?name={host}&type=A"))
                .header("Accept", "application/dns-json")
                .send()
                .await
                && let Ok(body) = res.json::<Value>().await
                && let Some(ip) = body["Answer"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|x| x["type"] == 1)
                    .filter_map(|x| x["data"].as_str()?.parse::<std::net::Ipv4Addr>().ok())
                    .find(|ip| {
                        !ip.is_private()
                            && !ip.is_loopback()
                            && !ip.is_link_local()
                            && !ip.is_unspecified()
                    })
            {
                builder = builder.resolve(host, (ip, 443).into());
                println!("Quick Tunnel DNS ready via {dns}");
                break;
            }
            sleep(Duration::from_secs(4)).await;
        }
        let http = builder.build()?;
        let call = |i: usize| {
            let builder = http
                .post(format!("{url}/{nonce}/{i}"))
                .header("cache-control", "no-store")
                .body("");
            async move {
                let res = builder.send().await.map_err(reqwest::Error::without_url)?;
                ensure!(
                    res.status() == StatusCode::OK && res.headers().contains_key("cf-ray"),
                    "CF status {}",
                    res.status()
                );
                Ok::<_, anyhow::Error>(
                    res.json::<Value>()
                        .await
                        .map_err(reqwest::Error::without_url)?,
                )
            }
        };
        let mut ready = false;
        for i in 0..24 {
            match call(0).await {
                Ok(v) if v["structuredContent"]["clicked"] == true => {
                    ready = true;
                    break;
                }
                Ok(v) => anyhow::bail!("Synthetic failure {:?}",v["structuredContent"]["code"]),
                Err(err) if i % 5 == 0 => eprintln!("CF probe {i} {err:#}"),
                _ => {}
            }
            sleep(Duration::from_secs(1)).await;
        }
        ensure!(ready, "No verified CF response");
        use base64::{Engine,engine::general_purpose::STANDARD};
        let mut samples=[vec![],vec![]];
        let mut wire=[[0usize;4];2];
        let mut errors=[0;2];
        for i in 0..23 {
            for k in [i%2,1-i%2] {
                counts();
                let start=Instant::now();
                let mut bytes=0;
                let mut images=0;
                let mut pixels=0;
                let mut ok=true;
                for _ in 0..[3,1][k] {
                    let v=match call(k).await {Ok(v)=>v,Err(e)=>{eprintln!("{e}");errors[k]+=1;ok=false;break}};
                    let data=&v["structuredContent"];
                    if k==0 {assert_eq!(data["clicked"],true)} else {
                        assert_eq!(data["ok"],true,"{data}");
                        assert_eq!(data["images"],1);
                        for j in 0..3 {assert_eq!(data["steps"][j]["data"]["clicked"],true)}
                    }
                    bytes+=serde_json::to_vec(&v)?.len();
                    for block in v["content"].as_array().unwrap().iter().filter(|b|b["type"]=="image"){
                        let png=STANDARD.decode(block["data"].as_str().unwrap())?;
                        assert!(png.starts_with(b"\x89PNG"));
                        pixels+=png.len();
                        images+=1;
                    }
                }
                let elapsed=start.elapsed().as_micros();
                if !ok{continue}
                let c=counts();
                assert_eq!(images,[3,1][k]);
                assert_eq!(&c[..2],&[images,images]);
                if i>=3{
                    samples[k].push((elapsed,bytes,pixels));
                    for j in 0..4 {wire[k][j]+=c[j]}
                }
            }
        }
        for (k,mut v) in samples.into_iter().enumerate(){
            v.sort();
            let n=v.len();
            ensure!(n>=18,"Insufficient samples");
            println!("CF {} n={n} p50={}us p95={}us wire={:?} images={} mean_json={} mean_png={} errors={}",["single","execute"][k],v[n.div_ceil(2)-1].0,v[(95*n).div_ceil(100)-1].0,wire[k],[3,1][k],v.iter().map(|x|x.1).sum::<usize>()/n,v.iter().map(|x|x.2).sum::<usize>()/n,errors[k]);
        }
        // Send a separate authenticated cancellation down the same tunnel.
        // Disconnect alone may be buffered by the reverse proxy.
        counts();
        let start=Instant::now();
        let (pending,signal)=tokio::join!(call(4),async {
            timeout(Duration::from_secs(8),async {
                while crate::gateway::WIRE.with(|c|c.get()[0])==0 {sleep(Duration::from_millis(5)).await;}
            }).await?;
            sleep(Duration::from_millis(120)).await;
            let t=Instant::now();
            let ack=call(5).await?;
            ensure!(ack["accepted"]==true,"Cancel not accepted");
            Ok::<_,anyhow::Error>((t,t.elapsed().as_millis()))
        });
        let (sent,ack)=signal?;
        let end=sent.elapsed().as_millis();
        let total=start.elapsed().as_millis();
        assert_eq!(pending?["structuredContent"]["code"],"COMMAND_CANCELLED");
        sleep(Duration::from_millis(1050)).await;
        let stats=counts();
        assert_eq!(stats[2],1);
        assert!(!lab.path.with_extension("late").exists());
        println!("CF COMMAND_CANCELLED ack={ack}ms both={end}ms total={total}ms wire={stats:?} late=0");
        for (i,code) in [(2,"BATCH_TIMEOUT"),(3,"FORBIDDEN")] {
            counts();
            let t=Instant::now();
            let (v,())=tokio::join!(call(i),async {
                if i==3 {
                    timeout(Duration::from_secs(8),async {
                        while crate::gateway::WIRE.with(|c|c.get()[0])==0 {sleep(Duration::from_millis(10)).await;}
                    }).await.unwrap();
                    sleep(Duration::from_millis(120)).await;
                    std::fs::remove_file(lab.gateway.store_dir.path().join("execution.dev")).unwrap();
                }
            });
            assert_eq!(v?["structuredContent"]["code"],code);
            let ms=t.elapsed().as_millis();
            sleep(Duration::from_millis(1050)).await;
            assert!(!lab.path.with_extension("late").exists());
            let c=counts();
            println!("CF {code} {ms}ms wire={c:?} late=0");
            if i==3 {assert_eq!(c[2],1)}
        }
        Ok(())
    }
    .await;
    if child.try_wait()?.is_none() {
        child.kill().await?;
    }
    _proxy.abort();
    if run.is_err() {
        let text = std::fs::read_to_string(&log)?;
        for line in text
            .lines()
            .filter(|s| s.contains("ERR") || s.contains("failed") || s.contains("Error"))
            .take(4)
        {
            eprintln!("{}", line.chars().take(180).collect::<String>());
        }
    }
    run
}
