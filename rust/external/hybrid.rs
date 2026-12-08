use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use rmcp::{
    ErrorData,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, JsonObject, Tool,
    },
};
use serde_json::{Value, json};
use tokio::{sync::Mutex, time::timeout};

use crate::{
    chrome::Browser,
    native_external::{self, BrowserTarget, PlaywrightContext},
    tools::ToolError,
};

use super::{ProcessProvider, Session, Settings};

const LIGHTHOUSE: &str = "chrome-devtools.lighthouse_audit";
const RUN_CODE: &str = "playwright.browser_run_code_unsafe";

pub(super) struct Provider {
    native: native_external::Provider,
    settings: Result<Settings, String>,
    upstream_tool: &'static Tool,
    link: Mutex<Option<Link>>,
    #[cfg(test)]
    close_before_dispatch: std::sync::atomic::AtomicBool,
}

struct Link {
    endpoint: String,
    playwright_context: Option<PlaywrightContext>,
    process: ProcessProvider,
}

impl Link {
    async fn disconnect(self) -> Result<(), ErrorData> {
        if let super::State::Ready(session) = self.process.state.into_inner() {
            let mut session = Arc::try_unwrap(session)
                .map_err(|_| routing_error("Playwright still has an active upstream call"))?;
            if !matches!(
                session
                    .client
                    .close_with_timeout(Duration::from_secs(5))
                    .await,
                Ok(Some(_))
            ) {
                return Err(routing_error("Playwright did not finish disconnecting"));
            }
        }
        Ok(())
    }
}

struct Attached<'a> {
    process: &'a ProcessProvider,
    session: Arc<Session>,
}

impl Attached<'_> {
    async fn invoke(&self, request: CallToolRequestParams) -> Result<CallToolResponse, ErrorData> {
        self.process
            .invoke_session(&self.session, request, true)
            .await
    }
}

pub(super) fn name_supported(name: &str) -> bool {
    matches!(name, "chrome-devtools" | "playwright")
}

pub(super) fn definition(name: &str) -> &'static Tool {
    static TOOLS: OnceLock<Vec<Tool>> = OnceLock::new();
    let name = if name == "chrome-devtools" {
        LIGHTHOUSE
    } else {
        RUN_CODE
    };
    TOOLS
        .get_or_init(|| {
            serde_json::from_str(include_str!("../native_external/hybrid_catalog.json"))
                .expect("pinned hybrid tool schemas")
        })
        .iter()
        .find(|tool| tool.name == name)
        .expect("hybrid catalog has both upstream tools")
}

impl Provider {
    #[cfg(test)]
    pub(super) async fn is_linked(&self) -> bool {
        self.link.lock().await.is_some()
    }

    #[cfg(test)]
    pub(super) fn delegated_tool(&self) -> &str {
        self.upstream_tool.name.as_ref()
    }

    #[cfg(test)]
    pub(super) async fn running_process_id(&self) -> Option<u32> {
        self.link
            .lock()
            .await
            .as_ref()?
            .process
            .running_process_id()
            .await
    }

    #[cfg(test)]
    pub(super) async fn disconnect_process(&self) {
        let link = self.link.lock().await;
        if let Some(link) = &*link {
            *link.process.state.lock().await = super::State::Empty;
        }
    }

    #[cfg(test)]
    pub(super) fn close_before_dispatch(&self) {
        self.close_before_dispatch
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(super) async fn current_playwright_target(&self) -> Result<BrowserTarget, ErrorData> {
        self.native
            .hybrid_target(&JsonObject::new())
            .await
            .map_err(native_error)
    }

    pub(super) fn new(
        native: native_external::Provider,
        settings: Result<Settings, String>,
        upstream_tool: &'static Tool,
    ) -> Self {
        Self {
            native,
            settings,
            upstream_tool,
            link: Mutex::new(None),
            #[cfg(test)]
            close_before_dispatch: Default::default(),
        }
    }

    pub(super) fn tools(&self) -> Vec<Tool> {
        let mut tools = self.native.tools();
        tools.retain(|tool| tool.name != self.upstream_tool.name);
        if self.settings.is_ok() {
            tools.push(self.upstream_tool.clone());
        }
        tools
    }

    pub(super) async fn call(
        &self,
        request: CallToolRequestParams,
    ) -> Result<CallToolResponse, ErrorData> {
        // Keep tab selection, endpoint binding, and dispatch serialized with native calls.
        let mut slot = self.link.lock().await;
        let (provider_name, tool_name) = request
            .name
            .split_once('.')
            .expect("validated provider name");
        if request.name != self.upstream_tool.name {
            #[cfg(test)]
            if let Some(probe) = super::dispatch_probe("rust") {
                return Ok(probe);
            }
            if provider_name == "playwright"
                && tool_name == "browser_tabs"
                && request.arguments.as_ref().is_some_and(|args| {
                    args.get("action").and_then(Value::as_str) == Some("new")
                        && args
                            .get("isolatedContext")
                            .and_then(Value::as_str)
                            .is_some_and(|context| !context.is_empty() && context != "default")
                })
            {
                // The pinned CDP client treats unfamiliar contexts as its default
                // context. Disconnect it before asking Chrome to create one.
                if let Some(link) = slot.take() {
                    link.disconnect().await?;
                }
            }
            let result = self
                .native
                .call(tool_name, request.arguments.unwrap_or_default())
                .await;
            if slot.is_some()
                && matches!(tool_name, "browser_close" | "browser_tabs")
                && !self.native.hybrid_browser_running().await
            {
                *slot = None;
            }
            return result.map(Into::into);
        }
        #[cfg(test)]
        if let Some(probe) = super::dispatch_probe("node") {
            return Ok(probe);
        }
        let args = request.arguments.as_ref().cloned().unwrap_or_default();
        let target = self
            .native
            .hybrid_target(&args)
            .await
            .map_err(native_error)?;
        if slot.as_ref().is_none_or(|link| {
            link.endpoint != target.endpoint || link.playwright_context != target.playwright_context
        }) {
            if provider_name == "playwright"
                && let Some(previous) = slot.take()
            {
                previous.disconnect().await?;
            }
            let settings = self.settings.clone().map(|mut settings| {
                if provider_name == "chrome-devtools" {
                    settings.server.args.retain(|arg| arg != "--autoConnect");
                    settings.server.args.extend([
                        "--wsEndpoint".into(),
                        target.endpoint.clone(),
                        "--experimentalStructuredContent".into(),
                        "--experimentalInteropTools".into(),
                    ]);
                } else {
                    settings.playwright_context = target
                        .playwright_context
                        .clone()
                        .filter(|context| context.scoped);
                    settings
                        .server
                        .args
                        .extend(["--cdp-endpoint".into(), target.endpoint.clone()]);
                }
                settings
            });
            *slot = Some(Link {
                endpoint: target.endpoint.clone(),
                playwright_context: target.playwright_context.clone(),
                process: ProcessProvider::with_settings(provider_name, settings),
            });
        }
        let process = &slot.as_ref().expect("linked provider").process;
        // Check the actual launched provider as well as the offline catalog.
        let session = process
            .connect()
            .await
            .map_err(|error| process.unavailable(error))?;
        let expected = &self.upstream_tool.input_schema;
        if !session
            .tools
            .iter()
            .any(|tool| tool.name == request.name && tool.input_schema == *expected)
        {
            return Err(routing_error(
                "The attached provider's schema differs from the pinned catalog",
            ));
        }
        let attached = Attached { process, session };
        let mut request = match request.name.as_ref() {
            LIGHTHOUSE => {
                let upstream_id = chrome_page(&attached, &target).await?;
                let mut request = request;
                request
                    .arguments
                    .get_or_insert_default()
                    .insert("pageId".into(), upstream_id);
                request
            }
            RUN_CODE => {
                playwright_page(&attached, &target).await?;
                request
            }
            _ => unreachable!("only the two pinned upstream tools are delegated"),
        };
        if self
            .native
            .hybrid_target(&args)
            .await
            .map_err(native_error)?
            != target
        {
            return Err(routing_error(
                "The selected browser or page changed during upstream attachment",
            ));
        }
        let guard = if request.name == RUN_CODE {
            let args = request.arguments.get_or_insert_default();
            if let Some(filename) = args.get("filename") {
                let Some(filename) = filename.as_str() else {
                    return Ok(native_external::failure("filename must be a string").into());
                };
                if !filename.is_empty() {
                    // The pinned provider resolves LLM files against its working
                    // directory and confines them to that directory or its output
                    // directory. The default output folder is inside this root.
                    // Read from a pinned file handle before wrapping the source.
                    let root = process
                        .settings
                        .as_ref()
                        .ok()
                        .and_then(|settings| settings.server.working_directory.clone())
                        .map_or_else(std::env::current_dir, Ok)
                        .map_err(routing_error)?;
                    let source = match native_external::read_hybrid_playwright_script(
                        &root,
                        std::path::Path::new(filename),
                    ) {
                        Ok(source) => source,
                        Err(error) => return Ok(native_external::failure(error.message()).into()),
                    };
                    args.insert("code".into(), json!(source));
                }
                args.remove("filename");
            }
            guard_code(args, &playwright_identity(&target)?)
        } else {
            None
        };
        #[cfg(test)]
        if self
            .close_before_dispatch
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            Browser::default()
                .with_targets(
                    || Ok(target.endpoint.clone()),
                    async |connection, _| {
                        connection
                            .send(
                                "Target.closeTarget",
                                json!({"targetId":target.target_id}),
                                None,
                            )
                            .await
                    },
                )
                .await
                .map_err(native_error)?;
        }
        let mut response = attached.invoke(request).await?;
        if let (Some((guarded, original)), CallToolResponse::Complete(result)) =
            (guard, &mut response)
        {
            for block in &mut result.content {
                if let ContentBlock::Text(text) = block {
                    let shown =
                        format!("### Ran Playwright code\n```js\nawait ({guarded})(page);\n```");
                    if text.text.contains(&shown) {
                        text.text = text.text.replacen(
                            &shown,
                            &format!(
                                "### Ran Playwright code\n```js\nawait ({original})(page);\n```"
                            ),
                            1,
                        );
                    }
                }
            }
        }
        Ok(response)
    }
}

fn guard_code(args: &mut JsonObject, identity: &str) -> Option<(String, String)> {
    let code = args
        .get("code")?
        .as_str()
        .filter(|code| !code.is_empty())?
        .to_owned();
    // Inspect the actual Page bound by defineTabTool before even evaluating the
    // user's function expression. It may be a replacement after a tab closed.
    let expression = json!(format!("({code}\n)"));
    let guarded = format!(
        "async page => {{ const getTarget = {PLAYWRIGHT_TARGET}; if (await getTarget(page) !== {} || page.isClosed()) throw new Error('The expected tab or context closed or changed before execution'); return await (0, eval)({expression})(page); }}",
        json!(identity)
    );
    args.insert("code".into(), json!(guarded));
    Some((guarded, code))
}

async fn chrome_page(process: &Attached<'_>, target: &BrowserTarget) -> Result<Value, ErrorData> {
    let listing = call(process, "chrome-devtools.list_pages", json!({})).await?;
    let entries = listing
        .structured_content
        .as_ref()
        .and_then(|data| data.get("pages"))
        .and_then(Value::as_array)
        .ok_or_else(|| routing_error("Chrome provider did not return a structured page list"))?;
    let browser = Browser::default();
    browser
        .with_targets(
            || Ok(target.endpoint.clone()),
            async |connection, targets| {
                if !targets
                    .iter()
                    .any(|entry| entry["targetId"] == target.target_id)
                {
                    return Err(ToolError::invalid(
                        "The Chrome target closed before it could be verified",
                    ));
                }
                for id in entries.iter().filter_map(|page| page["id"].as_u64()) {
                    let tab = call(process, "chrome-devtools.get_tab_id", json!({"pageId":id}))
                        .await
                        .map_err(|error| ToolError::invalid(error.message.into_owned()))?;
                    let tab_id = tab
                        .structured_content
                        .as_ref()
                        .and_then(|value| value["tabId"].as_str())
                        .ok_or_else(|| {
                            ToolError::invalid("Chrome provider returned no CDP tab identity")
                        })?;
                    let session = connection.attach(tab_id).await?;
                    let matches = timeout(Duration::from_secs(5), async {
                        let request = connection.request("Target.setAutoAttach", json!({
                    "autoAttach":true, "flatten":true, "waitForDebuggerOnStart":false,
                    "filter":[{"type":"page"},{"exclude":true}]
                }), Some(&session)).await?;
                        let mut matched = false;
                        loop {
                            let event = connection.receive().await?;
                            if event["id"] == request {
                                crate::chrome::Connection::response(event)?;
                                return Ok::<_, ToolError>(matched);
                            }
                            if event["sessionId"] == session
                                && event["method"] == "Target.attachedToTarget"
                                && event["params"]["targetInfo"]["targetId"] == target.target_id
                                && event["params"]["targetInfo"]["subtype"].is_null()
                            {
                                matched = true;
                            }
                        }
                    })
                    .await
                    .unwrap_or_else(|_| {
                        Err(ToolError::invalid("Timed out verifying the Chrome tab"))
                    });
                    let detached = connection.detach(&session).await;
                    if matches? {
                        detached?;
                        return Ok(json!(id));
                    }
                    detached?;
                }
                Err(ToolError::invalid(
                    "Could not prove that both Chrome providers selected the same target",
                ))
            },
        )
        .await
        .map_err(native_error)
}

async fn playwright_page(process: &Attached<'_>, target: &BrowserTarget) -> Result<(), ErrorData> {
    let identity = playwright_identity(target)?;
    let listing = call(process, "playwright.browser_tabs", json!({"action":"list"})).await?;
    let entries = listing
        .content
        .iter()
        .filter_map(|block| block.as_text())
        .flat_map(|block| block.text.lines())
        .filter_map(|line| {
            let (index, tab) = line.strip_prefix("- ")?.split_once(':')?;
            Some((index.parse::<u64>().ok(), tab.starts_with(" (current)")))
        })
        .filter_map(|(index, current)| Some((index?, current)));
    let mut entries: Vec<_> = entries.collect();
    // Prefer the currently selected tab, but prove identity even for equal URLs.
    entries.sort_by_key(|&(_, current)| !current);
    for (position, (index, current)) in entries.into_iter().enumerate() {
        if position != 0 || !current {
            call(
                process,
                "playwright.browser_tabs",
                json!({"action":"select","index":index}),
            )
            .await?;
        }
        if playwright_target_id(process).await?.as_deref() == Some(identity.as_str()) {
            return Ok(());
        }
    }
    Err(routing_error(
        "Could not prove that both Playwright providers selected the same target",
    ))
}

fn playwright_identity(target: &BrowserTarget) -> Result<String, ErrorData> {
    let context = target
        .playwright_context
        .as_ref()
        .ok_or_else(|| routing_error("No Chrome context was verified for the selected tab"))?;
    Ok(json!([target.target_id, context.id]).to_string())
}

async fn playwright_target_id(process: &Attached<'_>) -> Result<Option<String>, ErrorData> {
    let reply = call(process, RUN_CODE, json!({"code":PLAYWRIGHT_TARGET})).await?;
    Ok(reply
        .content
        .iter()
        .filter_map(|block| block.as_text())
        .flat_map(|block| block.text.lines())
        .find_map(|line| serde_json::from_str::<String>(line).ok()))
}

// This fixed probe reads the selected Page's real target and context through the
// pinned provider. Raw CDP never becomes part of the public hybrid interface.
const PLAYWRIGHT_TARGET: &str = "async page => { const cdp = await page.context().newCDPSession(page); try { const { targetInfo } = await cdp.send('Target.getTargetInfo'); return JSON.stringify([targetInfo.targetId, targetInfo.browserContextId]); } finally { await cdp.detach(); } }";

async fn call(
    process: &Attached<'_>,
    name: &str,
    args: Value,
) -> Result<CallToolResult, ErrorData> {
    let arguments: JsonObject = args.as_object().expect("fixed routing arguments").clone();
    match process
        .invoke(CallToolRequestParams::new(name.to_owned()).with_arguments(arguments))
        .await?
    {
        CallToolResponse::Complete(result) if result.is_error != Some(true) => Ok(result),
        CallToolResponse::Complete(result) => Err(routing_error(
            result
                .content
                .iter()
                .filter_map(|block| block.as_text())
                .map(|block| block.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        )),
        _ => Err(routing_error(
            "Unexpected upstream response while identifying the browser tab",
        )),
    }
}

fn native_error(error: ToolError) -> ErrorData {
    routing_error(error.message().to_owned())
}

fn routing_error(message: impl std::fmt::Display) -> ErrorData {
    ErrorData::internal_error(format!("Hybrid browser: {message}"), None)
}

#[cfg(test)]
pub(super) async fn test_chrome() -> anyhow::Result<()> {
    use anyhow::{Context as _, ensure};
    use axum::{Router, response::Html, routing::get};
    use tokio::net::TcpListener;

    let Some(root) = std::env::var_os("AGENTBRIDGE_TEST_EXTERNAL_ROOT") else {
        return Ok(());
    };
    let config: super::Config =
        serde_json::from_value(json!({"enabled":["chrome-devtools"],"hybridBrowsers":true}))?;
    let host = super::Host::with_root(&config, &[], std::path::Path::new(&root));
    let catalogs = host.catalogs().await;
    assert!(catalogs[0].tools.iter().any(|tool| tool.name == LIGHTHOUSE));
    assert!(!host.hybrid_linked("chrome-devtools").await);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/", listener.local_addr()?);
    let router = Router::new().route("/", get(|| async {
        Html("<!doctype html><html lang=en><title>Hybrid audit</title><main><input id=hybrid-field></main></html>")
    })).route("/other", get(|| async {
        Html("<!doctype html><html lang=en><title>Other hybrid tab</title><input id=other-field></html>")
    }));
    struct Server(tokio::task::JoinHandle<std::io::Result<()>>);
    impl Drop for Server {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _server = Server(tokio::spawn(
        async move { axum::serve(listener, router).await },
    ));
    let invoke = async |name: &str, arguments: Value| -> anyhow::Result<CallToolResult> {
        let response = host
            .call(
                CallToolRequestParams::new(format!("chrome-devtools.{name}"))
                    .with_arguments(arguments.as_object().context("hybrid args")?.clone()),
            )
            .await?;
        match response {
            CallToolResponse::Complete(result) => Ok(result),
            _ => anyhow::bail!("unexpected continuation"),
        }
    };
    let first = invoke("new_page", json!({"url":base})).await?;
    let other_url = format!("{base}other");
    let other = invoke("new_page", json!({"url":other_url})).await?;
    let page_id = |result: &CallToolResult, url: &str| -> anyhow::Result<Value> {
        let info = result
            .structured_content
            .as_ref()
            .context("native page result")?;
        Ok(info["pages"]
            .as_array()
            .context("native pages")?
            .iter()
            .rev()
            .find(|page| page["url"] == url)
            .context("native target page")?["id"]
            .clone())
    };
    let page = page_id(&first, &base)?;
    let other = page_id(&other, &other_url)?;
    let update = invoke("evaluate_script", json!({"pageId":page,"function":"() => document.querySelector('input').id = 'hybrid-mutated-field'"})).await?;
    ensure!(update.is_error != Some(true), "{:?}", update.content);
    assert!(!host.hybrid_linked("chrome-devtools").await);
    let duplicate = invoke("new_page", json!({"url":base})).await?;
    let duplicate_page = page_id(&duplicate, &base)?;
    assert_ne!(page, duplicate_page);
    let report_dir = tempfile::tempdir()?;
    let started = std::time::Instant::now();
    let result = invoke(
        "lighthouse_audit",
        json!({"pageId":page,"mode":"snapshot","outputDirPath":report_dir.path()}),
    )
    .await?;
    let cold = started.elapsed();
    ensure!(result.is_error != Some(true), "{:?}", result.content);
    let audit = &result
        .structured_content
        .as_ref()
        .context("upstream Lighthouse result")?["lighthouseResult"];
    assert_eq!(audit["summary"]["url"], base);
    let failed = audit["failedAudits"]
        .as_array()
        .context("Lighthouse failure audits")?;
    let labels = failed
        .iter()
        .find(|audit| audit["id"] == "label")
        .context("Lighthouse label rule")?;
    assert!(
        labels["nodes"][0]["snippet"]
            .as_str()
            .is_some_and(|value| value.contains("hybrid-mutated-field")),
        "{labels}"
    );
    assert!(host.hybrid_linked("chrome-devtools").await);
    invoke("close_page", json!({"pageId":duplicate_page})).await?;
    invoke("close_page", json!({"pageId":page})).await?;
    let stale = invoke("lighthouse_audit", json!({"pageId":page,"mode":"snapshot"}))
        .await
        .unwrap_err();
    assert!(format!("{stale:#}").contains("No page found"), "{stale:#}");
    invoke("close_page", json!({"pageId":other})).await?;
    eprintln!(
        "Hybrid Lighthouse verified a Rust-created, mutated nonselected tab with a duplicate URL and rejected stale tabs; cold audit={cold:?}"
    );
    Ok(())
}
