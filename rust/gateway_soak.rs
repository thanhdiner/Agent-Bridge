use super::*;
use crate::{
    files::{WorkspaceConfig, Workspaces},
    shared_agents::{Agents, DUPLICATE_SESSION},
};
use axum::{
    Router,
    extract::{State, ws::WebSocketUpgrade},
    routing::get,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::watch,
    task::JoinHandle,
};

const DEVICE: &str = "isolated-soak-device";
const HELD: &str = "isolated-soak-unacknowledged-command";

#[derive(Clone, Copy)]
enum Link {
    Open,
    DropReplies,
    DropBoth,
    Close,
}

struct Gateway {
    agents: Arc<Agents>,
    listener: JoinHandle<std::io::Result<()>>,
    address: std::net::SocketAddr,
}

impl Gateway {
    async fn start() -> Result<Self> {
        let agents = Arc::new(Agents::default());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let app = Router::new()
            .route(
                "/hubs/agent",
                get(
                    |State(agents): State<Arc<Agents>>, ws: WebSocketUpgrade| async move {
                        ws.on_upgrade(move |socket| async move {
                            if let Err(error) = agents.run(socket, DEVICE.into(), || true).await {
                                eprintln!("soak gateway session: {error}");
                            }
                        })
                    },
                ),
            )
            .with_state(agents.clone());
        Ok(Self {
            agents,
            address,
            listener: tokio::spawn(async { axum::serve(listener, app).await }),
        })
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.agents.disconnect(DEVICE);
        self.listener.abort();
    }
}

async fn proxy_connection(
    incoming: TcpStream,
    upstream: std::net::SocketAddr,
    mut link: watch::Receiver<Link>,
    sent: Arc<AtomicUsize>,
) -> std::io::Result<()> {
    let outgoing = TcpStream::connect(upstream).await?;
    let (mut client, mut to_client) = incoming.into_split();
    let (mut gateway, mut to_gateway) = outgoing.into_split();
    let mut mode = *link.borrow_and_update();
    let mut upstream_buffer = [0; 8192];
    let mut downstream_buffer = [0; 8192];
    let needle = HELD.as_bytes();
    let mut tail = Vec::new();

    loop {
        if matches!(mode, Link::Close) {
            return Ok(());
        }
        tokio::select! {
            biased;
            changed = link.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                mode = *link.borrow_and_update();
            }
            count = client.read(&mut upstream_buffer) => {
                let count = count?;
                if count == 0 {
                    return Ok(());
                }
                if matches!(mode, Link::Open) {
                    to_gateway.write_all(&upstream_buffer[..count]).await?;
                }
            }
            count = gateway.read(&mut downstream_buffer) => {
                let count = count?;
                if count == 0 {
                    return Ok(());
                }
                if !matches!(mode, Link::DropBoth) {
                    let previous = tail.len();
                    tail.extend_from_slice(&downstream_buffer[..count]);
                    for (offset, window) in tail.windows(needle.len()).enumerate() {
                        if offset + needle.len() > previous && window == needle {
                            sent.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    tail.drain(..tail.len().saturating_sub(needle.len() - 1));
                    to_client.write_all(&downstream_buffer[..count]).await?;
                }
            }
        }
    }
}

async fn wait_seconds(seconds: u64, condition: impl Fn() -> bool) -> Result<()> {
    time::timeout(Duration::from_secs(seconds), async {
        while !condition() {
            time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("soak state deadline")
}

fn read_command(id: &str, path: &Path) -> Value {
    json!({"deviceId":DEVICE,"commandId":id,"commandType":"ListDirectoryCommand","path":path})
}

async fn verify_duplicate(address: std::net::SocketAddr) -> Result<()> {
    let (mut duplicate, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/hubs/agent")).await?;
    send(&mut duplicate, &json!({"protocol":"json","version":1})).await?;
    let mut input = String::new();
    let answer = time::timeout(Duration::from_secs(5), async {
        loop {
            receive(&mut duplicate, &mut input).await?;
            if let Some(value) = frame(&mut input)? {
                return Ok::<_, anyhow::Error>(value);
            }
        }
    })
    .await??;
    ensure!(
        answer["error"] == DUPLICATE_SESSION,
        "duplicate session was accepted"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "bounded real-time loopback soak, up to 20 cycles and 30 minutes"]
async fn reconnect_soak() -> Result<()> {
    time::timeout(Duration::from_secs(30 * 60), async {
        let root = tempfile::tempdir_in(env::current_dir()?)?;
        std::fs::write(root.path().join("marker.txt"), b"read only")?;
        let agent = Agent::new(Workspaces::new(vec![WorkspaceConfig {
            alias: "soak".into(),
            path: root.path().to_owned(),
            writable: false,
            description: None,
        }])?, false);
        let external = Arc::new(external::Host::with_root(&external::Config::default(), &[], root.path()));
        let mut gateway = Gateway::start().await?;
        let (destination, upstream) = watch::channel(gateway.address);
        let (link, rx) = watch::channel(Link::Open);
        let sent = Arc::new(AtomicUsize::new(0));
        let observed = sent.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let proxy_address = listener.local_addr()?;
        let proxy = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let Ok((client, _)) = accepted else { break; };
                        let address = *upstream.borrow();
                        connections.spawn(proxy_connection(client, address, rx.clone(), observed.clone()));
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        });
        let lock_directory = tempfile::tempdir()?;
        let client = tokio::spawn(run_at(agent, external, Config {
            device_id: Some(DEVICE.into()),
            ..Config::default()
        }, Some(format!("http://{proxy_address}")), lock_directory.path().to_owned()));

        let result = async {
            wait_seconds(15, || gateway.agents.online(DEVICE)).await?;
            for cycle in 1..=20 {
                verify_duplicate(gateway.address).await?;
                let command = read_command(HELD, root.path());
                link.send(Link::DropReplies)?;
                let agents = gateway.agents.clone();
                let interrupted = tokio::spawn(async move { agents.invoke(DEVICE, command).await });
                wait_seconds(4, || sent.load(Ordering::Relaxed) >= cycle).await?;
                let fault = time::Instant::now();
                let scenario = match cycle % 4 {
                    0 => {
                        link.send(Link::DropBoth)?;
                        wait_seconds(60, || !gateway.agents.online(DEVICE)).await?;
                        "bidirectional_loss"
                    }
                    1 => {
                        link.send(Link::Close)?;
                        wait_seconds(15, || !gateway.agents.online(DEVICE)).await?;
                        "socket_close"
                    }
                    2 => {
                        let new = Gateway::start().await?;
                        let previous = std::mem::replace(&mut gateway, new);
                        drop(previous);
                        destination.send(gateway.address)?;
                        "gateway_restart"
                    }
                    _ => {
                        wait_seconds(60, || !gateway.agents.online(DEVICE)).await?;
                        "agent_to_gateway_loss"
                    }
                };
                let failed = time::timeout(Duration::from_secs(10), interrupted).await??;
                ensure!(failed.is_err(), "interrupted call returned a success");
                let restore = time::Instant::now();
                link.send(Link::Open)?;
                wait_seconds(110, || gateway.agents.online(DEVICE)).await?;
                let read = read_command(&uuid::Uuid::new_v4().to_string(), root.path());
                let result = time::timeout(Duration::from_secs(10), gateway.agents.invoke(DEVICE, read)).await??;
                ensure!(result["success"] == true && result["data"]["totalFiles"] == 1, "post-recovery read failed: {result}");
                ensure!(sent.load(Ordering::Relaxed) == cycle, "unacknowledged command was replayed");
                eprintln!("soak cycle={cycle} scenario={scenario} fault_ms={} recovery_ms={} duplicate=rejected replay=0", elapsed_ms(fault, restore), restore.elapsed().as_millis());
            }
            Ok::<_, anyhow::Error>(())
        }.await;
        client.abort();
        proxy.abort();
        result
    }).await.context("30-minute soak deadline")?
}

fn elapsed_ms(start: time::Instant, end: time::Instant) -> u128 {
    end.duration_since(start).as_millis()
}
