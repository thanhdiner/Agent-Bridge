use std::{
    collections::HashMap,
    env,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    net::TcpStream,
    sync::Mutex,
    time::{Instant, timeout, timeout_at},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use crate::tools::{ToolError, ToolResult, parse, within};

const MAX_MESSAGE: usize = 8 * 1024 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECTION_CLOSED: &str = "CHROME_CONNECTION_CLOSED";
static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);
const INSPECTABLE: &[&str] = &[
    "page",
    "iframe",
    "service_worker",
    "worker",
    "shared_worker",
    "background_page",
    "webview",
    "other",
    "tab",
];

#[derive(Default)]
pub struct Browser(Arc<Mutex<Option<Connection>>>);

pub(crate) struct Connection {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    id: u64,
    endpoint: String,
    generation: u64,
    reusable: bool,
    listeners: HashMap<String, EventListener>,
    pumping: bool,
}

#[derive(Clone)]
struct EventListener {
    observe: Arc<dyn Fn(&Value) + Send + Sync>,
    descendants: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Args {
    url_contains: Option<String>,
    max_results: Option<i32>,
    target_id: Option<String>,
    frame_id: Option<String>,
    max_nodes: Option<i32>,
    function: Option<String>,
}

impl Browser {
    pub async fn execute(&self, command: &str, input: Value) -> ToolResult {
        let args = parse(input)?;
        self.execute_with_endpoint(command, args, profile_endpoint)
            .await
    }

    async fn execute_with_endpoint(
        &self,
        command: &str,
        args: Args,
        resolve_endpoint: impl Fn() -> ToolResult<String>,
    ) -> ToolResult {
        self.with_targets(resolve_endpoint, async |connection, targets| {
            connection.execute(command, args, &targets).await
        })
        .await
    }

    pub(crate) async fn with_targets<T>(
        &self,
        resolve_endpoint: impl Fn() -> ToolResult<String>,
        operation: impl AsyncFnOnce(&mut Connection, Vec<Value>) -> ToolResult<T>,
    ) -> ToolResult<T> {
        self.with_targets_for(resolve_endpoint, COMMAND_TIMEOUT, operation)
            .await
    }

    pub(crate) async fn with_targets_for<T>(
        &self,
        resolve_endpoint: impl Fn() -> ToolResult<String>,
        budget: Duration,
        operation: impl AsyncFnOnce(&mut Connection, Vec<Value>) -> ToolResult<T>,
    ) -> ToolResult<T> {
        let mut slot = self.0.lock().await;
        let endpoint = resolve_endpoint()?;
        let cached = slot
            .take()
            .filter(|connection| connection.endpoint == endpoint);
        let reused = cached.is_some();
        let mut connection = match cached {
            Some(connection) => connection,
            None => Connection::connect(&endpoint).await?,
        };
        let mut deadline = Instant::now() + budget;
        let mut targets = timeout_at(deadline, connection.get_targets()).await;
        // Reconnect only if the stale socket closed before we attached to a target.
        if reused && matches!(&targets, Ok(Err(error)) if error.code() == CONNECTION_CLOSED) {
            drop(connection);
            connection = Connection::connect(&resolve_endpoint()?).await?;
            deadline = Instant::now() + budget;
            targets = timeout_at(deadline, connection.get_targets()).await;
        }
        let result = match targets {
            Ok(Ok(targets)) => timeout_at(deadline, operation(&mut connection, targets)).await,
            Ok(Err(error)) => Ok(Err(error)),
            Err(error) => Err(error),
        };
        match result {
            Ok(result) => {
                if connection.reusable
                    && !result
                        .as_ref()
                        .err()
                        .is_some_and(|error| error.code() == CONNECTION_CLOSED)
                {
                    if !connection.pumping && !connection.listeners.is_empty() {
                        connection.pumping = true;
                        self.pump_events(connection.generation);
                    }
                    *slot = Some(connection);
                }
                result
            }
            Err(_) => Err(ToolError::new(
                "COMMAND_TIMEOUT",
                "Chrome DevTools did not finish the request",
            )),
        }
    }
    // A new child can pause for diagnostic initialization between tool calls.
    // Read idle events without racing an in-flight command for its response.
    fn pump_events(&self, generation: u64) {
        let browser = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(5)).await;
                let Some(browser) = browser.upgrade() else {
                    break;
                };
                let Ok(mut slot) = browser.try_lock() else {
                    continue;
                };
                let Some(connection) = slot.as_mut().filter(|c| c.generation == generation) else {
                    break;
                };
                if connection.listeners.is_empty() {
                    connection.pumping = false;
                    break;
                }
                match timeout(Duration::from_millis(5), connection.read_message()).await {
                    Ok(Ok(message)) => {
                        if connection.observe_message(&message).await.is_err() {
                            *slot = None;
                            break;
                        }
                    }
                    Ok(Err(_)) => {
                        *slot = None;
                        break;
                    }
                    Err(_) => {}
                }
            }
        });
    }
}

impl Connection {
    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    async fn connect(endpoint: &str) -> ToolResult<Self> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let (socket, _) = timeout(
            Duration::from_secs(120),
            connect_async_with_config(endpoint, Some(config), true),
        )
        .await
        .map_err(|_| {
            chrome_error(
                "Chrome connection timed out. Approve the connection in Chrome when prompted.",
            )
        })?
        .map_err(|_| {
            chrome_error("Chrome declined the local DevTools connection or is unavailable")
        })?;
        Ok(Self {
            socket,
            id: 0,
            endpoint: endpoint.to_owned(),
            generation: NEXT_CONNECTION.fetch_add(1, Ordering::Relaxed),
            reusable: true,
            listeners: HashMap::new(),
            pumping: false,
        })
    }

    pub(crate) async fn send(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> ToolResult {
        let id = self.request(method, params, session).await?;
        loop {
            let message = self.receive().await?;
            if message["id"] == id {
                return Self::response(message);
            }
        }
    }

    pub(crate) async fn request(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> ToolResult<u64> {
        self.id = self.id.wrapping_add(1);
        let id = self.id;
        let mut request = json!({"id":id,"method":method,"params":params});
        if let Some(session) = session {
            request["sessionId"] = json!(session);
        }
        self.socket
            .send(Message::Text(request.to_string().into()))
            .await
            .map_err(|_| closed())?;
        Ok(id)
    }

    pub(crate) async fn receive(&mut self) -> ToolResult<Value> {
        let message = self.read_message().await?;
        self.observe_message(&message).await?;
        Ok(message)
    }

    async fn read_message(&mut self) -> ToolResult<Value> {
        while let Some(incoming) = self.socket.next().await {
            let incoming = incoming.map_err(|_| closed())?;
            let Message::Text(text) = incoming else {
                if matches!(incoming, Message::Close(_)) {
                    return Err(closed());
                }
                continue;
            };
            return serde_json::from_str(&text)
                .map_err(|_| chrome_error("Chrome returned invalid JSON"));
        }
        Err(closed())
    }

    async fn observe_message(&mut self, message: &Value) -> ToolResult<()> {
        if let Some(session) = message["sessionId"].as_str()
            && let Some(listener) = self.listeners.get(session)
        {
            (listener.observe)(message);
            if listener.descendants
                && message["method"] == "Target.attachedToTarget"
                && let Some(child) = message["params"]["sessionId"].as_str()
                && let Some(kind @ ("iframe" | "worker")) =
                    message["params"]["targetInfo"]["type"].as_str()
            {
                self.listeners.insert(child.to_owned(), listener.clone());
                // Queue child initialization without consuming replies to the
                // command whose receive loop delivered this event.
                self.request(
                    "Network.enable",
                    json!({"maxPostDataSize":65536}),
                    Some(child),
                )
                .await?;
                self.request("Runtime.enable", json!({}), Some(child))
                    .await?;
                if kind == "iframe" {
                    self.request("Log.enable", json!({}), Some(child)).await?;
                }
                self.request(
                    "Target.setAutoAttach",
                    diagnostic_auto_attach(),
                    Some(child),
                )
                .await?;
                if message["params"]["waitingForDebugger"] == true {
                    self.request("Runtime.runIfWaitingForDebugger", json!({}), Some(child))
                        .await?;
                }
            }
        }
        if message["method"] == "Target.detachedFromTarget"
            && let Some(session) = message["params"]["sessionId"].as_str()
        {
            self.listeners.remove(session);
        }
        Ok(())
    }

    pub(crate) async fn listen_for_diagnostics(
        &mut self,
        session: &str,
        observe: impl Fn(&Value) + Send + Sync + 'static,
    ) -> ToolResult<()> {
        self.listeners.insert(
            session.to_owned(),
            EventListener {
                observe: Arc::new(observe),
                descendants: true,
            },
        );
        self.send(
            "Target.setAutoAttach",
            diagnostic_auto_attach(),
            Some(session),
        )
        .await?;
        Ok(())
    }

    pub(crate) fn is_listening(&self, session: &str) -> bool {
        self.listeners.contains_key(session)
    }

    pub(crate) fn response(mut response: Value) -> ToolResult {
        if let Some(message) = response["error"]["message"].as_str() {
            return Err(chrome_error(&message.chars().take(500).collect::<String>()));
        }
        Ok(response["result"].take())
    }

    pub(crate) async fn attach(&mut self, target_id: &str) -> ToolResult<String> {
        let result = self
            .send(
                "Target.attachToTarget",
                json!({"targetId":target_id,"flatten":true}),
                None,
            )
            .await?;
        result["sessionId"]
            .as_str()
            .map(ToOwned::to_owned)
            .ok_or_else(|| chrome_error("Chrome did not attach to the selected target"))
    }

    pub(crate) async fn detach(&mut self, session: &str) -> ToolResult<()> {
        self.listeners.remove(session);
        let result = timeout(
            Duration::from_secs(3),
            self.send(
                "Target.detachFromTarget",
                json!({"sessionId":session}),
                None,
            ),
        )
        .await;
        match result {
            Ok(result) => result.map(drop),
            Err(_) => {
                self.reusable = false;
                Err(closed())
            }
        }
    }

    pub(crate) async fn get_targets(&mut self) -> ToolResult<Vec<Value>> {
        let mut response = self.send("Target.getTargets", json!({}), None).await?;
        match response["targetInfos"].take() {
            Value::Array(targets) => Ok(targets),
            _ => Err(chrome_error("Chrome returned no target list")),
        }
    }

    async fn execute(&mut self, command: &str, args: Args, targets: &[Value]) -> ToolResult {
        if command == "ChromeTargetsListCommand" {
            let limit = within(args.max_results.unwrap_or(100), 1, 300, "maxResults")? as usize;
            let query = args.url_contains.unwrap_or_default();
            if query.len() > 500 {
                return Err(ToolError::invalid("urlContains exceeds 500 bytes"));
            }
            let query = query.to_lowercase();
            let selected:Vec<_>=targets.iter().filter(|target|text(target,"url").to_lowercase().contains(&query))
                .take(limit).map(|target|json!({"targetId":short(target,"targetId",100),"type":short(target,"type",100),
                    "title":short(target,"title",512),"url":short(target,"url",4096),
                    "browserContextId":short(target,"browserContextId",100),"attached":target["attached"]==true})).collect();
            return Ok(json!({"targets":selected,"returned":selected.len()}));
        }
        let target_id = args
            .target_id
            .as_deref()
            .filter(|id| valid_id(id))
            .ok_or_else(|| ToolError::invalid("Invalid targetId"))?;
        if args.frame_id.as_deref().is_some_and(|id| !valid_id(id)) {
            return Err(ToolError::invalid("Invalid frameId"));
        }
        let target = targets
            .iter()
            .find(|target| {
                target["targetId"] == target_id && INSPECTABLE.contains(&text(target, "type"))
            })
            .ok_or_else(|| {
                ToolError::new(
                    "TARGET_NOT_FOUND",
                    "The Chrome target is no longer available",
                )
            })?;
        if text(target, "type") == "service_worker" {
            if command == "ChromeTargetSnapshotCommand" {
                return Ok(
                    json!({"targetId":target_id,"type":"service_worker","url":short(target,"url",4096),
                    "frames":[],"nodes":[],"returnedNodes":0}),
                );
            }
            if args.frame_id.is_some() {
                return Err(ToolError::invalid("A service worker has no frames"));
            }
        }
        if command == "ChromeTargetEvaluateCommand"
            && !args
                .function
                .as_deref()
                .is_some_and(|body| !body.trim().is_empty() && body.len() <= 100_000)
        {
            return Err(ToolError::invalid(
                "function must contain 1 to 100000 bytes",
            ));
        }
        let session = self.attach(target_id).await?;
        let result = self.attached(command, &args, target, &session).await;
        let _ = self.detach(&session).await;
        result
    }

    async fn attached(
        &mut self,
        command: &str,
        args: &Args,
        target: &Value,
        session: &str,
    ) -> ToolResult {
        let target_id = args.target_id.as_deref().unwrap();
        let mut frames = Vec::new();
        if command == "ChromeTargetSnapshotCommand" || args.frame_id.is_some() {
            let value = self
                .send("Page.getFrameTree", json!({}), Some(session))
                .await?;
            frame_list(&value["frameTree"], &mut frames);
            if args
                .frame_id
                .as_deref()
                .is_some_and(|id| !frames.iter().any(|frame| frame["frameId"] == id))
            {
                return Err(ToolError::new(
                    "FRAME_NOT_FOUND",
                    "The requested frame is not part of this Chrome target",
                ));
            }
        }
        if command == "ChromeTargetSnapshotCommand" {
            let limit = within(args.max_nodes.unwrap_or(250), 1, 1000, "maxNodes")? as usize;
            let params = args
                .frame_id
                .as_deref()
                .map_or_else(|| json!({}), |frame| json!({"frameId":frame}));
            let ax = self
                .send("Accessibility.getFullAXTree", params, Some(session))
                .await?;
            let nodes:Vec<_>=ax["nodes"].as_array().iter().flat_map(|nodes|nodes.iter())
                .filter(|node|node["ignored"]!=true).take(limit)
                .map(|node|json!({"nodeId":short(node,"nodeId",100),"parentId":short(node,"parentId",100),
                    "role":short(&node["role"],"value",100),"name":short(&node["name"],"value",1024),
                    "backendDOMNodeId":node["backendDOMNodeId"]})).collect();
            return Ok(
                json!({"targetId":target_id,"type":text(target,"type"),"url":short(target,"url",4096),
                "frames":frames,"nodes":nodes,"returnedNodes":nodes.len()}),
            );
        }
        let mut params = json!({"expression":format!("({})()",args.function.as_deref().unwrap()),
            "awaitPromise":true,"returnByValue":true,"userGesture":false});
        if let Some(frame) = args.frame_id.as_deref() {
            let world = self
                .send(
                    "Page.createIsolatedWorld",
                    json!({"worldName":"AgentBridge","frameId":frame}),
                    Some(session),
                )
                .await?;
            params["contextId"] = json!(
                world["executionContextId"]
                    .as_i64()
                    .ok_or_else(|| chrome_error("Chrome did not create a frame context"))?
            );
        }
        let output = self.send("Runtime.evaluate", params, Some(session)).await?;
        if let Some(error) = output.get("exceptionDetails") {
            return Err(ToolError::new(
                "JAVASCRIPT_EXCEPTION",
                error.to_string().chars().take(1024).collect::<String>(),
            ));
        }
        let node = &output["result"];
        if node["value"].to_string().len() > 2 * 1024 * 1024 {
            return Err(ToolError::new(
                "RESULT_LIMIT_EXCEEDED",
                "The evaluated value exceeds 2 MiB",
            ));
        }
        Ok(
            json!({"targetId":target_id,"frameId":args.frame_id,"type":text(node,"type"),
            "subtype":text(node,"subtype"),"value":node["value"],"description":short(node,"description",2048)}),
        )
    }
}

fn diagnostic_auto_attach() -> Value {
    json!({
        "autoAttach":true, "waitForDebuggerOnStart":true, "flatten":true,
        "filter":[{"type":"iframe"},{"type":"worker"},{"exclude":true}],
    })
}

fn frame_list(tree: &Value, frames: &mut Vec<Value>) {
    let mut stack = vec![tree];
    while let Some(node) = stack.pop() {
        let frame = &node["frame"];
        if frame.is_null() || frames.len() >= 256 {
            break;
        }
        frames.push(
            json!({"frameId":short(frame,"id",100),"parentId":short(frame,"parentId",100),
            "url":short(frame,"url",4096),"name":short(frame,"name",512)}),
        );
        if let Some(children) = node["childFrames"].as_array() {
            stack.extend(children.iter().rev());
        }
    }
}

pub(crate) fn profile_endpoint() -> ToolResult<String> {
    let root = env::var_os("AGENTBRIDGE_CHROME_USER_DATA_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("LOCALAPPDATA")
                .map(|value| Path::new(&value).join("Google/Chrome/User Data"))
        })
        .ok_or_else(|| chrome_error("Chrome profile directory is unavailable"))?;
    endpoint_for_profile(&root)
}

pub(crate) fn endpoint_for_profile(root: &Path) -> ToolResult<String> {
    let file = std::fs::File::open(root.join("DevToolsActivePort"))
        .map_err(|_| chrome_error("Enable local remote debugging in Chrome first"))?;
    let mut content = String::new();
    file.take(4097)
        .read_to_string(&mut content)
        .map_err(|_| chrome_error("Chrome DevToolsActivePort is unreadable"))?;
    parse_endpoint(&content)
}

fn parse_endpoint(content: &str) -> ToolResult<String> {
    if content.len() > 4096 {
        return Err(chrome_error("Chrome DevToolsActivePort is too long"));
    }
    let mut lines = content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let port = lines
        .next()
        .and_then(|line| line.parse::<u16>().ok())
        .filter(|port| *port != 0)
        .ok_or_else(|| chrome_error("Chrome DevToolsActivePort contains an invalid port"))?;
    let id = lines
        .next()
        .and_then(|line| line.strip_prefix("/devtools/browser/"))
        .filter(|id| valid_id(id))
        .ok_or_else(|| {
            chrome_error("Chrome DevToolsActivePort contains an invalid browser path")
        })?;
    Ok(format!("ws://127.0.0.1:{port}/devtools/browser/{id}"))
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && value
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
}
fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name].as_str().unwrap_or_default()
}
fn short(value: &Value, name: &str, limit: usize) -> String {
    text(value, name).chars().take(limit).collect()
}
fn chrome_error(message: &str) -> ToolError {
    ToolError::new("CHROME_TARGET_FAILED", message)
}
fn closed() -> ToolError {
    ToolError::new(CONNECTION_CLOSED, "The Chrome DevTools connection closed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    #[tokio::test]
    async fn target_tools_reuse_browser_socket_and_attach_only_to_selected_targets() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "ws://{}/devtools/browser/fixture",
            listener.local_addr().unwrap()
        );
        let fixture = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(socket).await.unwrap();
            while let Some(Ok(Message::Text(payload))) = socket.next().await {
                let request: Value = serde_json::from_str(&payload).unwrap();
                let result = match request["method"].as_str().unwrap() {
                    "Target.getTargets" => json!({"targetInfos":[
                        {"targetId":"page1","type":"page","url":"https://browser.test/","title":"fixture"},
                        {"targetId":"worker1","type":"service_worker","url":"chrome-extension://fixture/worker.js"}]}),
                    "Target.attachToTarget" => {
                        assert_eq!(request["params"]["targetId"], "page1");
                        json!({"sessionId":"fixture-session"})
                    }
                    "Page.getFrameTree" => {
                        assert_eq!(request["sessionId"], "fixture-session");
                        json!({"frameTree":{"frame":{"id":"frame1","url":"https://browser.test/"}}})
                    }
                    "Page.createIsolatedWorld" => {
                        assert_eq!(request["params"]["frameId"], "frame1");
                        json!({"executionContextId":4})
                    }
                    "Accessibility.getFullAXTree" => {
                        json!({"nodes":[{"nodeId":"1","role":{"value":"button"},"name":{"value":"Read"}}]})
                    }
                    "Runtime.evaluate" => {
                        assert_eq!(request["params"]["contextId"], 4);
                        assert_eq!(request["params"]["userGesture"], false);
                        json!({"result":{"type":"string","value":"fixture"}})
                    }
                    "Target.detachFromTarget" => json!({}),
                    other => panic!("Unexpected method {other}"),
                };
                socket
                    .send(Message::Text(
                        json!({"id":request["id"],"result":result})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
        });
        let browser = Browser::default();
        let resolve = || Ok(endpoint.clone());
        let listed = browser
            .execute_with_endpoint(
                "ChromeTargetsListCommand",
                Args {
                    url_contains: Some("browser.test".into()),
                    ..Default::default()
                },
                resolve,
            )
            .await
            .unwrap();
        assert_eq!(listed["returned"], 1);
        let snapshot = browser
            .execute_with_endpoint(
                "ChromeTargetSnapshotCommand",
                Args {
                    target_id: Some("page1".into()),
                    ..Default::default()
                },
                resolve,
            )
            .await
            .unwrap();
        assert_eq!(snapshot["frames"][0]["frameId"], "frame1");
        assert_eq!(snapshot["nodes"][0]["name"], "Read");
        let result = browser
            .execute_with_endpoint(
                "ChromeTargetEvaluateCommand",
                Args {
                    target_id: Some("page1".into()),
                    frame_id: Some("frame1".into()),
                    function: Some("() => document.title".into()),
                    ..Default::default()
                },
                resolve,
            )
            .await
            .unwrap();
        assert_eq!(result["value"], "fixture");
        drop(browser);
        fixture.await.unwrap();
        assert!(
            parse_endpoint("9222\n/devtools/browser/fixture\n")
                .unwrap()
                .starts_with("ws://127.0.0.1:")
        );
        assert!(parse_endpoint("9222\n/devtools/browser/invalid?token=yes").is_err());
    }

    #[tokio::test]
    async fn reconnects_before_dispatch_but_does_not_repeat_an_evaluation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "ws://{}/devtools/browser/fixture",
            listener.local_addr().unwrap()
        );
        let fixture = tokio::spawn(async move {
            let target = json!({"targetInfos":[{"targetId":"page1","type":"page"}]});
            let (socket, _) = listener.accept().await.unwrap();
            let mut first = accept_async(socket).await.unwrap();
            reply(&mut first, "Target.getTargets", target.clone()).await;
            first.close(None).await.unwrap();
            drop(first);

            let (socket, _) = listener.accept().await.unwrap();
            let mut second = accept_async(socket).await.unwrap();
            reply(&mut second, "Target.getTargets", target.clone()).await;
            reply(&mut second, "Target.getTargets", target).await;
            reply(
                &mut second,
                "Target.attachToTarget",
                json!({"sessionId":"fixture-session"}),
            )
            .await;
            let evaluation = next_request(&mut second, "Runtime.evaluate").await;
            assert_eq!(evaluation["sessionId"], "fixture-session");
            second.close(None).await.unwrap();
        });

        timeout(Duration::from_secs(5), async {
            let browser = Browser::default();
            let resolve = || Ok(endpoint.clone());
            for _ in 0..2 {
                let listed = browser
                    .execute_with_endpoint("ChromeTargetsListCommand", Args::default(), resolve)
                    .await
                    .unwrap();
                assert_eq!(listed["returned"], 1);
            }
            let error = browser
                .execute_with_endpoint(
                    "ChromeTargetEvaluateCommand",
                    Args {
                        target_id: Some("page1".into()),
                        function: Some("() => document.title".into()),
                        ..Default::default()
                    },
                    resolve,
                )
                .await
                .unwrap_err();
            assert_eq!(error.code(), CONNECTION_CLOSED);
            fixture.await.unwrap();
        })
        .await
        .unwrap();
    }

    async fn next_request(socket: &mut WebSocketStream<TcpStream>, method: &str) -> Value {
        let Some(Ok(Message::Text(payload))) = socket.next().await else {
            panic!("Expected {method} request")
        };
        let request: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(request["method"], method);
        request
    }

    async fn reply(socket: &mut WebSocketStream<TcpStream>, method: &str, result: Value) {
        let request = next_request(socket, method).await;
        socket
            .send(Message::Text(
                json!({"id":request["id"],"result":result})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
    }
}
