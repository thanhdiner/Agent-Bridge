use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::extract::ws::{Message, WebSocket};
use rmcp::model::Tool;
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time,
};
use uuid::Uuid;

use crate::external::{self, MAX_SHARED_CATALOG_BYTES, MAX_SHARED_TOOLS, SHARED_COMMAND};

const SEPARATOR: char = '\x1e';
const MAX_MESSAGE: usize = 10 * 1024 * 1024;
const MAX_PENDING: usize = 4;
pub(crate) const DUPLICATE_SESSION: &str = "A Windows Agent is already connected for this device";

#[derive(Default)]
pub struct Agents(Mutex<HashMap<String, Connection>>);

struct Connection {
    generation: Uuid,
    jobs: mpsc::Sender<Job>,
    stop: watch::Sender<bool>,
    external: BTreeMap<String, Tool>,
}

#[cfg(feature = "dev-execution")]
struct BatchWatch {
    check: Box<dyn Fn() -> bool + Send>,
    last: time::Instant,
    progress: Option<mpsc::Sender<usize>>,
}
struct Job {
    #[cfg(feature = "dev-execution")]
    progress: Option<mpsc::Sender<usize>>,
    command: Value,
    reply: oneshot::Sender<Value>,
    expected_tool: Option<Tool>,
    authorize: Option<Box<dyn Fn() -> bool + Send>>,
}

impl Job {
    fn busy(&self) -> Value {
        json!({
            "commandId": self.command["commandId"], "success": false,
            "error": {"code":"COMMAND_CAPACITY_EXCEEDED","message":"Windows Agent is busy. The command was not dispatched."}
        })
    }

    fn catalog_changed(&self) -> Value {
        json!({
            "commandId": self.command["commandId"], "success": false,
            "error": {"code":"INVALID_REQUEST","message":"The selected device no longer matches the shared tool catalog. Refresh tools/list."}
        })
    }

    fn access_changed(&self) -> Value {
        json!({
            "commandId": self.command["commandId"], "success": false,
            "error": {"code":"FORBIDDEN","message":"Device access changed before dispatch. The command was not sent."}
        })
    }
}

pub(super) fn same_tool_contract(left: &Tool, right: &Tool) -> bool {
    left.input_schema == right.input_schema
        && left.output_schema == right.output_schema
        && left.annotations == right.annotations
}

impl Agents {
    pub fn online(&self, id: &str) -> bool {
        self.0.lock().unwrap().contains_key(id)
    }

    pub fn disconnect(&self, id: &str) {
        if let Some(connection) = self.0.lock().unwrap().remove(id) {
            let _ = connection.stop.send(true);
        }
    }

    pub fn external_tools(&self, id: &str) -> Vec<Tool> {
        self.0
            .lock()
            .unwrap()
            .get(id)
            .map(|connection| connection.external.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn catalog(&self, id: &str) -> (bool, Vec<String>) {
        self.0.lock().unwrap().get(id).map_or_else(
            || (false, Vec::new()),
            |connection| (true, connection.external.keys().cloned().collect()),
        )
    }

    #[cfg(test)]
    pub async fn invoke(&self, id: &str, command: Value) -> Result<Value> {
        self.invoke_checked(id, command, None, None).await
    }

    pub async fn invoke_checked(
        &self,
        id: &str,
        command: Value,
        expected_tool: Option<Tool>,
        authorize: Option<Box<dyn Fn() -> bool + Send>>,
    ) -> Result<Value> {
        self.invoke_with_progress(
            id,
            command,
            expected_tool,
            authorize,
            #[cfg(feature = "dev-execution")]
            None,
        )
        .await
    }

    pub async fn invoke_with_progress(
        &self,
        id: &str,
        command: Value,
        expected_tool: Option<Tool>,
        authorize: Option<Box<dyn Fn() -> bool + Send>>,
        #[cfg(feature = "dev-execution")] progress: Option<mpsc::Sender<usize>>,
    ) -> Result<Value> {
        let external = command["commandType"] == SHARED_COMMAND;
        let timeout_seconds = match command["commandType"].as_str() {
            #[cfg(feature = "dev-execution")]
            Some(crate::execution::COMMAND) => 125,
            Some(SHARED_COMMAND) => 125,
            Some(
                "ChromeTargetsListCommand"
                | "ChromeTargetSnapshotCommand"
                | "ChromeTargetEvaluateCommand",
            ) => 185,
            Some(
                "BrowserExtensionInspectCommand"
                | "DomEventTraceCommand"
                | "VisualRegressionCompareCommand",
            ) => 270,
            Some("ProjectVerifyCommand" | "ExtensionDevWorkflowCommand") => {
                command["timeoutSeconds"]
                    .as_u64()
                    .unwrap_or(300)
                    .clamp(1, 900)
                    + 150
            }
            Some("PowerShellExecuteCommand" | "PowerShellExecuteVisibleCommand") => {
                command["timeoutSeconds"]
                    .as_u64()
                    .unwrap_or(120)
                    .clamp(1, 900)
                    + 5
            }
            Some("GitPushCommand") => {
                command["timeoutSeconds"]
                    .as_u64()
                    .unwrap_or(120)
                    .clamp(10, 900)
                    + 10
            }
            Some("UiWaitCommand" | "ProcessWaitCommand" | "WindowWaitCommand") => {
                command["timeoutMs"]
                    .as_u64()
                    .unwrap_or(10_000)
                    .clamp(1, 300_000)
                    .div_ceil(1000)
                    + 7
            }
            Some("AppOpenCommand" | "AppLaunchCommand") => {
                command["timeoutMs"]
                    .as_u64()
                    .unwrap_or(15_000)
                    .clamp(1, 300_000)
                    .div_ceil(1000)
                    + 10
            }
            Some("AppCloseCommand" | "ProcessKillCommand") => {
                command["timeoutMs"]
                    .as_u64()
                    .unwrap_or(5_000)
                    .clamp(1, 300_000)
                    .div_ceil(1000)
                    + 10
            }
            Some("ProcessTreeSupervisorCommand")
                if command["action"]
                    .as_str()
                    .is_some_and(|action| action.trim().eq_ignore_ascii_case("kill")) =>
            {
                command["timeoutMs"]
                    .as_u64()
                    .unwrap_or(5000)
                    .clamp(1, 300_000)
                    .div_ceil(1000)
                    + 10
            }
            Some("ProcessTreeSupervisorCommand") => 125,
            _ => 45,
        };
        let sender = {
            let connections = self.0.lock().unwrap();
            let connection = connections.get(id).context("Windows Agent is offline")?;
            if external {
                let name = command["toolName"]
                    .as_str()
                    .context("Missing external tool name")?;
                ensure!(
                    connection.external.contains_key(name),
                    "External tool is unavailable on this Windows device"
                );
            }
            connection.jobs.clone()
        };
        let (reply, receiver) = oneshot::channel();
        match sender.try_send(Job {
            #[cfg(feature = "dev-execution")]
            progress,
            command,
            reply,
            expected_tool,
            authorize,
        }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(job)) => return Ok(job.busy()),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                anyhow::bail!("Windows Agent disconnected before dispatch")
            }
        }
        time::timeout(Duration::from_secs(timeout_seconds), receiver)
            .await
            .context("Windows Agent timed out")?
            .context("Windows Agent disconnected")
    }

    pub async fn run(
        &self,
        mut socket: WebSocket,
        device_id: String,
        authenticate: impl FnOnce() -> bool,
    ) -> Result<()> {
        let mut input = String::new();
        let handshake = time::timeout(Duration::from_secs(10), async {
            loop {
                receive(&mut socket, &mut input).await?;
                if let Some(message) = frame(&mut input)? {
                    return Ok::<_, anyhow::Error>(message);
                }
            }
        })
        .await
        .context("Windows Agent handshake timed out")??;
        ensure!(
            handshake["protocol"] == "json" && handshake["version"] == 1,
            "Unsupported SignalR handshake"
        );
        let generation = Uuid::new_v4();
        let (jobs, receiver) = mpsc::channel(MAX_PENDING);
        let (stop, stopped) = watch::channel(false);
        // An authenticated second connection must not cancel in-flight
        // commands on the incumbent. A new session can register after close
        // or after the incumbent's heartbeat expires.
        let registered = {
            let mut connections = self.0.lock().unwrap();
            match connections.entry(device_id.clone()) {
                std::collections::hash_map::Entry::Occupied(_) => false,
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(Connection {
                        generation,
                        jobs,
                        stop,
                        external: BTreeMap::new(),
                    });
                    true
                }
            }
        };
        if !registered {
            send(&mut socket, json!({"error":DUPLICATE_SESSION})).await?;
            return Ok(());
        }
        let registration = Registration {
            agents: self,
            device_id: &device_id,
            generation,
        };
        ensure!(authenticate(), "Device credential was revoked");
        send(&mut socket, json!({"agentBridgeExternalCatalog":1})).await?;
        eprintln!("Windows Agent connected ({device_id})");
        serve(&mut socket, input, receiver, stopped, &registration).await
    }
}

struct Registration<'a> {
    agents: &'a Agents,
    device_id: &'a str,
    generation: Uuid,
}

impl Registration<'_> {
    fn matches_catalog(&self, expected: &Tool) -> bool {
        self.agents
            .0
            .lock()
            .unwrap()
            .get(self.device_id)
            .filter(|current| current.generation == self.generation)
            .and_then(|current| current.external.get(expected.name.as_ref()))
            .is_some_and(|actual| same_tool_contract(expected, actual))
    }

    fn update_catalog(&self, catalog: BTreeMap<String, Tool>) {
        let mut connections = self.agents.0.lock().unwrap();
        if let Some(current) = connections
            .get_mut(self.device_id)
            .filter(|current| current.generation == self.generation)
            .filter(|current| current.external != catalog)
        {
            eprintln!(
                "Windows Agent registered {} external tools ({})",
                catalog.len(),
                self.device_id
            );
            current.external = catalog;
        }
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut connections = self.agents.0.lock().unwrap();
        if connections
            .get(self.device_id)
            .is_some_and(|current| current.generation == self.generation)
        {
            connections.remove(self.device_id);
        }
    }
}

struct InputWatch {
    until: time::Instant,
    expiry: u64,
    authorize: Box<dyn Fn() -> bool + Send>,
}

async fn cancel_input(socket: &mut WebSocket, key: &str) -> Result<()> {
    send(
        socket,
        json!({"type":1,"target":"CancelInput","arguments":[key]}),
    )
    .await
}

async fn serve(
    socket: &mut WebSocket,
    mut input: String,
    mut jobs: mpsc::Receiver<Job>,
    mut stopped: watch::Receiver<bool>,
    registration: &Registration<'_>,
) -> Result<()> {
    let mut pending = HashMap::<String, oneshot::Sender<Value>>::new();
    #[cfg(feature = "dev-execution")]
    let mut batches = HashMap::<String, BatchWatch>::new();
    let mut sessions = HashMap::<String, InputWatch>::new();
    let mut requests = HashMap::<String, String>::new();
    let mut check = time::interval(Duration::from_millis(if cfg!(feature = "dev-execution") {
        50
    } else {
        200
    }));
    check.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut ping = time::interval(Duration::from_secs(10));
    ping.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut last_received = time::Instant::now();
    loop {
        while let Some(message) = frame(&mut input)? {
            match message["type"].as_u64() {
                #[cfg(feature = "dev-execution")]
                Some(1) if message["target"] == "BatchProgress" => {
                    let args = &message["arguments"];
                    if let Some(tx) = args[0]
                        .as_str()
                        .and_then(|id| batches.get(id))
                        .and_then(|b| b.progress.as_ref())
                        && let Some(n @ 1..=32) = args[1].as_u64()
                    {
                        let _ = tx.try_send(n as usize);
                    }
                }
                Some(1) if message["target"] == "SubmitResult" => {
                    let result = &message["arguments"][0];
                    if let Some(reply) = result["commandId"]
                        .as_str()
                        .and_then(|key| pending.remove(key))
                    {
                        #[cfg(feature = "dev-execution")]
                        batches.remove(result["commandId"].as_str().unwrap());
                        let key = requests.remove(result["commandId"].as_str().unwrap());
                        if reply.send(result.clone()).is_err()
                            && let Some(key) = key
                        {
                            cancel_input(socket, &key).await?;
                        }
                    }
                }
                Some(1) if message["target"] == "UpdateExternalCatalog" => {
                    match parse_catalog(&message["arguments"][0]) {
                        Ok(catalog) => registration.update_catalog(catalog),
                        Err(error) => {
                            eprintln!("Ignoring invalid Windows Agent tool catalog: {error}")
                        }
                    }
                }
                Some(7) => return Ok(()),
                _ => {}
            }
        }

        #[cfg(feature = "dev-execution")]
        let watching = !batches.is_empty();
        #[cfg(not(feature = "dev-execution"))]
        let watching = false;
        tokio::select! {
            biased;
            _ = stopped.changed() => return Ok(()),
            _ = check.tick(), if watching || !sessions.is_empty() || !requests.is_empty()=>{
                #[cfg(feature="dev-execution")]
                for id in batches.keys().cloned().collect::<Vec<_>>(){
                    let BatchWatch{check:valid,last,..}=batches.get_mut(&id).unwrap();
                    if pending.get(&id).is_none_or(|p|p.is_closed()) || !valid(){
                        batches.remove(&id);
                        if let Some(reply)=pending.remove(&id){
                            let _=reply.send(json!({"commandId":id,"success":false,"error":{"code":"FORBIDDEN","message":"Batch grant revoked"}}));
                        }
                        send(socket,json!({"type":1,"target":"CancelBatch","arguments":[id]})).await?;
                    }else if last.elapsed()>=Duration::from_millis(400){
                        *last=time::Instant::now();
                        send(socket,json!({"type":1,"target":"RenewBatch","arguments":[id]})).await?;
                    }
                }
                let mut cancel=std::collections::BTreeSet::new();
                requests.retain(|id,key|{
                    if pending.get(id).is_none_or(|reply|reply.is_closed()){
                        cancel.insert(key.clone());
                        false
                    }else{true}
                });
                sessions.retain(|key,watch|{
                    if watch.expiry<=jsonwebtoken::get_current_timestamp() || !(watch.authorize)(){
                        cancel.insert(key.clone());
                        return false
                    }
                    watch.until>time::Instant::now()
                });
                for key in cancel{cancel_input(socket,&key).await?;}
            }
            _ = ping.tick() => {
                ensure!(last_received.elapsed() < Duration::from_secs(35), "Windows Agent stopped responding");
                send(socket, json!({"type":6})).await?;
            }
            message = receive(socket, &mut input) => { message?; last_received = time::Instant::now(); }
            job = jobs.recv() => {
                let Some(mut job) = job else { return Ok(()) };
                pending.retain(|_, reply| !reply.is_closed());
                if job.reply.is_closed() {
                    continue;
                }
                if job.expected_tool.as_ref().is_some_and(|tool| !registration.matches_catalog(tool)) {
                    let changed = job.catalog_changed();
                    let _ = job.reply.send(changed);
                    continue;
                }
                let cleanup=matches!(job.command["commandType"].as_str(),Some("ReleaseAllCommand"|"KeyUpCommand"|"MouseUpCommand"|"HoldExtendCommand"));
                if pending.len() >= MAX_PENDING + if cleanup {4}else{0} {
                    let busy = job.busy();
                    let _ = job.reply.send(busy);
                    continue;
                }
                if job.authorize.as_ref().is_some_and(|authorize| !authorize()) || job.command["inputExpiry"].as_u64().is_some_and(|exp|exp<=jsonwebtoken::get_current_timestamp()) {
                    let denied = job.access_changed();
                    let _ = job.reply.send(denied);
                    continue;
                }
                let id = job.command["commandId"].as_str().context("Missing command ID")?.to_owned();
                #[cfg(feature="dev-execution")]
                if job.command["commandType"]==crate::execution::COMMAND{
                    let Some(check)=job.authorize.take() else{
                        let denied=job.access_changed();
                        let _=job.reply.send(denied);
                        continue;
                    };
                    batches.insert(id.clone(),BatchWatch{check,last:time::Instant::now(),progress:job.progress.take()});
                }
                if let Some(key)=job.command["inputOwner"].as_str(){
                    requests.insert(id.clone(),key.to_owned());
                    if (job.command["captureExpiry"].is_u64() || matches!(job.command["commandType"].as_str(),Some("MouseDownCommand"|"KeyDownCommand"|"HoldExtendCommand"))) && let Some(authorize)=job.authorize.take(){
                        // Maximum dispatch wait plus maximum live lease. A renewal replaces this watch.
                        sessions.insert(key.to_owned(),InputWatch{until:time::Instant::now()+Duration::from_secs(106),expiry:job.command["inputExpiry"].as_u64().unwrap_or_default(),authorize});
                    }
                }
                pending.insert(id, job.reply);
                send(socket, json!({"type":1,"target":"ReceiveCommand","arguments":[job.command]})).await?;
            }
        }
    }
}

pub(super) fn parse_catalog(value: &Value) -> Result<BTreeMap<String, Tool>> {
    let items = value.as_array().context("Expected a tool array")?;
    ensure!(
        items.len() <= MAX_SHARED_TOOLS,
        "Tool catalog has too many entries"
    );
    ensure!(
        value.to_string().len() <= MAX_SHARED_CATALOG_BYTES,
        "Tool catalog is too large"
    );
    let mut catalog = BTreeMap::new();
    for item in items {
        let tool: Tool = serde_json::from_value(item.clone()).context("Invalid tool definition")?;
        ensure!(
            external::shared_schema_compatible(&tool),
            "Invalid external tool name or schema"
        );
        let previous = catalog.insert(tool.name.to_string(), external::shared_definition(tool));
        ensure!(previous.is_none(), "Duplicate external tool");
    }
    Ok(catalog)
}

fn frame(buffer: &mut String) -> Result<Option<Value>> {
    let Some(end) = buffer.find(SEPARATOR) else {
        return Ok(None);
    };
    let value = serde_json::from_str(&buffer[..end])?;
    buffer.drain(..=end);
    Ok(Some(value))
}

async fn receive(socket: &mut WebSocket, buffer: &mut String) -> Result<()> {
    match socket.recv().await.transpose()? {
        Some(Message::Text(message)) => {
            ensure!(
                buffer.len() + message.len() <= MAX_MESSAGE,
                "Windows Agent message exceeds limit"
            );
            buffer.push_str(&message);
        }
        Some(Message::Close(_)) | None => anyhow::bail!("Windows Agent disconnected"),
        Some(_) => {}
    }
    Ok(())
}

async fn send(socket: &mut WebSocket, value: Value) -> Result<()> {
    let mut payload = value.to_string();
    ensure!(
        payload.len() < MAX_MESSAGE,
        "Windows Agent command exceeds limit"
    );
    payload.push(SEPARATOR);
    time::timeout(
        Duration::from_secs(10),
        socket.send(Message::Text(payload.into())),
    )
    .await??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::State, extract::ws::WebSocketUpgrade, routing::get};
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Arc;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::{
        MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message as ClientMessage,
    };

    const DEVICE: &str = "device-11111111111111111111111111111111";
    type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

    async fn connect(url: &str) -> (Client, Value) {
        let (mut socket, _) = connect_async(url).await.unwrap();
        send_client(&mut socket, json!({"protocol":"json","version":1})).await;
        let handshake = next_message(&mut socket).await;
        (socket, handshake)
    }

    async fn send_client(socket: &mut Client, body: Value) {
        socket
            .send(ClientMessage::Text(format!("{body}{SEPARATOR}").into()))
            .await
            .unwrap();
    }

    async fn next_message(socket: &mut Client) -> Value {
        time::timeout(Duration::from_secs(3), async {
            loop {
                if let ClientMessage::Text(text) = socket.next().await.unwrap().unwrap() {
                    let mut buffer = text.to_string();
                    let value = frame(&mut buffer).unwrap().unwrap();
                    if value["type"] != 6 {
                        return value;
                    }
                    send_client(socket, json!({"type":6})).await;
                }
            }
        })
        .await
        .unwrap()
    }

    async fn fixture() -> (Arc<Agents>, String, tokio::task::JoinHandle<()>) {
        let agents = Arc::new(Agents::default());
        let app = Router::new()
            .route(
                "/hubs/agent",
                get(
                    |State(agents): State<Arc<Agents>>, ws: WebSocketUpgrade| async move {
                        ws.on_upgrade(move |socket| async move {
                            let _ = agents.run(socket, DEVICE.into(), || true).await;
                        })
                    },
                ),
            )
            .with_state(agents.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/hubs/agent", listener.local_addr().unwrap());
        let server = tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
        (agents, url, server)
    }

    fn dispatch(
        agents: &Arc<Agents>,
        id: u64,
        kind: &str,
    ) -> tokio::task::JoinHandle<Result<Value>> {
        let agents = agents.clone();
        let command = json!({"deviceId":DEVICE,"commandId":id.to_string(),"commandType":kind});
        tokio::spawn(async move { agents.invoke(DEVICE, command).await })
    }

    async fn receive_job(socket: &mut Client, id: u64) {
        let message = next_message(socket).await;
        assert_eq!(message["target"], "ReceiveCommand");
        assert_eq!(message["arguments"][0]["commandId"], id.to_string());
    }

    async fn complete_job(socket: &mut Client, id: u64) {
        send_client(
            socket,
            json!({"type":1,"target":"SubmitResult","arguments":[
                {"commandId":id.to_string(),"success":true,"data":{"fixture":id}}
            ]}),
        )
        .await;
    }

    #[tokio::test]
    async fn input_sessions_cancel_on_dropped_request_and_revocation() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (agents, url, server) = fixture().await;
        let (mut socket, _) = connect(&url).await;
        for id in 1..=2 {
            let grant = Arc::new(AtomicBool::new(true));
            let allowed = grant.clone();
            let agent = agents.clone();
            let command = json!({"deviceId":DEVICE,"commandType":"KeyDownCommand","commandId":id.to_string(),"inputOwner":id.to_string(),"inputExpiry":jsonwebtoken::get_current_timestamp()+120});
            let job = tokio::spawn(async move {
                agent
                    .invoke_checked(
                        DEVICE,
                        command,
                        None,
                        Some(Box::new(move || allowed.load(Ordering::SeqCst))),
                    )
                    .await
            });
            receive_job(&mut socket, id).await;
            if id == 1 {
                job.abort();
            } else {
                complete_job(&mut socket, id).await;
                job.await.unwrap().unwrap();
                grant.store(false, Ordering::SeqCst);
            }
            let cancel = next_message(&mut socket).await;
            assert_eq!(cancel["target"], "CancelInput");
            assert_eq!(cancel["arguments"][0], id.to_string());
        }
        server.abort();
    }

    #[tokio::test]
    async fn duplicate_cannot_interrupt_command_and_reconnect_never_replays_it() {
        let (agents, url, server) = fixture().await;
        let (mut active, handshake) = connect(&url).await;
        assert_eq!(handshake["agentBridgeExternalCatalog"], 1);
        let first = dispatch(&agents, 1, "ScreenScreenshotCommand");
        receive_job(&mut active, 1).await;
        let (_duplicate, handshake) = connect(&url).await;
        assert_eq!(handshake["error"], DUPLICATE_SESSION);
        assert!(agents.online(DEVICE));
        complete_job(&mut active, 1).await;
        assert_eq!(first.await.unwrap().unwrap()["data"]["fixture"], 1);

        let write = dispatch(&agents, 2, "FileWriteCommand");
        receive_job(&mut active, 2).await;
        drop(active);
        let failed = time::timeout(Duration::from_secs(3), write)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(failed.to_string().contains("disconnected"));
        time::timeout(Duration::from_secs(3), async {
            while agents.online(DEVICE) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let (mut resumed, handshake) = connect(&url).await;
        assert_eq!(handshake["agentBridgeExternalCatalog"], 1);
        for (id, kind) in [
            (3, "ListDirectoryCommand"),
            (4, "ScreenScreenshotCommand"),
            (5, "ListDirectoryCommand"),
        ] {
            let call = dispatch(&agents, id, kind);
            // If the write were replayed, its ID would arrive here first.
            receive_job(&mut resumed, id).await;
            complete_job(&mut resumed, id).await;
            assert_eq!(call.await.unwrap().unwrap()["data"]["fixture"], id);
        }
        assert!(agents.online(DEVICE));
        server.abort();
    }

    #[tokio::test]
    async fn saturated_session_returns_capacity_error_and_keeps_serving() {
        let (agents, url, server) = fixture().await;
        let (mut socket, _) = connect(&url).await;
        let mut pending = Vec::new();
        for id in 1..=MAX_PENDING as u64 {
            pending.push((id, dispatch(&agents, id, "ListDirectoryCommand")));
            receive_job(&mut socket, id).await;
        }
        let result = time::timeout(
            Duration::from_secs(3),
            dispatch(&agents, 99, "FileWriteCommand"),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(result["error"]["code"], "COMMAND_CAPACITY_EXCEEDED");
        assert!(agents.online(DEVICE));
        for (id, call) in pending {
            complete_job(&mut socket, id).await;
            assert_eq!(call.await.unwrap().unwrap()["data"]["fixture"], id);
        }
        let next = dispatch(&agents, 100, "ListDirectoryCommand");
        receive_job(&mut socket, 100).await;
        complete_job(&mut socket, 100).await;
        assert_eq!(next.await.unwrap().unwrap()["data"]["fixture"], 100);
        server.abort();
    }

    #[test]
    fn catalog_reserves_device_selection_and_rejects_ambiguous_tools() {
        let definition = json!({
            "name":"fixture.echo",
            "inputSchema":{"type":"object","properties":{"value":{"type":"string"}},"additionalProperties":false},
            "annotations":{"readOnlyHint":true},
        });
        let catalog = parse_catalog(&json!([definition])).unwrap();
        let tool = &catalog["fixture.echo"];
        assert_eq!(
            tool.input_schema["properties"]["deviceId"]["type"],
            "string"
        );
        assert_eq!(tool.input_schema["properties"]["value"]["type"], "string");
        assert_eq!(tool.annotations.as_ref().unwrap().read_only_hint, None);
        assert!(parse_catalog(&json!([definition, definition])).is_err());
        let mut native_name = definition.clone();
        native_name["name"] = json!("fs_read");
        assert!(parse_catalog(&json!([native_name])).is_err());
        let mut device_argument = definition;
        device_argument["inputSchema"]["properties"]["deviceId"] = json!({"type":"string"});
        assert!(parse_catalog(&json!([device_argument])).is_err());
    }

    #[tokio::test]
    async fn a_queued_command_without_current_permission_is_never_sent() -> Result<()> {
        let (agents, url, server) = fixture().await;
        let (mut socket, handshake) = connect(&url).await;
        assert_eq!(handshake["agentBridgeExternalCatalog"], 1);
        let request =
            json!({"deviceId":DEVICE,"commandId":"denied","commandType":"FileWriteCommand"});
        let denied = agents
            .invoke_checked(DEVICE, request, None, Some(Box::new(|| false)))
            .await?;
        assert_eq!(denied["error"]["code"], "FORBIDDEN");
        let next = dispatch(&agents, 100, "ListDirectoryCommand");
        receive_job(&mut socket, 100).await;
        complete_job(&mut socket, 100).await;
        assert_eq!(next.await??["data"]["fixture"], 100);
        server.abort();
        Ok(())
    }
}
