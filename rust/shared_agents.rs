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

#[derive(Default)]
pub struct Agents(Mutex<HashMap<String, Connection>>);

struct Connection {
    generation: Uuid,
    jobs: mpsc::Sender<Job>,
    stop: watch::Sender<bool>,
    external: BTreeMap<String, Tool>,
}

struct Job {
    command: Value,
    reply: oneshot::Sender<Value>,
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

    pub async fn invoke(&self, id: &str, command: Value) -> Result<Value> {
        let external = command["commandType"] == SHARED_COMMAND;
        let timeout_seconds = match command["commandType"].as_str() {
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
        sender
            .try_send(Job { command, reply })
            .context("Windows Agent is disconnected or busy")?;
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
        let (jobs, receiver) = mpsc::channel(4);
        let (stop, stopped) = watch::channel(false);
        let previous = self.0.lock().unwrap().insert(
            device_id.clone(),
            Connection {
                generation,
                jobs,
                stop,
                external: BTreeMap::new(),
            },
        );
        if let Some(previous) = previous {
            let _ = previous.stop.send(true);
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
    fn update_catalog(&self, catalog: BTreeMap<String, Tool>) {
        let mut connections = self.agents.0.lock().unwrap();
        if let Some(current) = connections
            .get_mut(self.device_id)
            .filter(|current| current.generation == self.generation)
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

async fn serve(
    socket: &mut WebSocket,
    mut input: String,
    mut jobs: mpsc::Receiver<Job>,
    mut stopped: watch::Receiver<bool>,
    registration: &Registration<'_>,
) -> Result<()> {
    let mut pending = HashMap::<String, oneshot::Sender<Value>>::new();
    let mut ping = time::interval(Duration::from_secs(10));
    let mut last_received = time::Instant::now();
    loop {
        while let Some(message) = frame(&mut input)? {
            match message["type"].as_u64() {
                Some(1) if message["target"] == "SubmitResult" => {
                    let result = &message["arguments"][0];
                    if let Some(reply) = result["commandId"]
                        .as_str()
                        .and_then(|key| pending.remove(key))
                    {
                        let _ = reply.send(result.clone());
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

        tokio::select! {
            biased;
            _ = stopped.changed() => return Ok(()),
            message = receive(socket, &mut input) => { message?; last_received = time::Instant::now(); }
            job = jobs.recv() => {
                let Some(job) = job else { return Ok(()) };
                pending.retain(|_, reply| !reply.is_closed());
                if job.reply.is_closed() || pending.len() >= 4 {
                    continue;
                }
                let id = job.command["commandId"].as_str().context("Missing command ID")?.to_owned();
                pending.insert(id, job.reply);
                send(socket, json!({"type":1,"target":"ReceiveCommand","arguments":[job.command]})).await?;
            }
            _ = ping.tick() => {
                ensure!(last_received.elapsed() < Duration::from_secs(35), "Windows Agent stopped responding");
                send(socket, json!({"type":6})).await?;
            }
        }
    }
}

fn parse_catalog(value: &Value) -> Result<BTreeMap<String, Tool>> {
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
}
