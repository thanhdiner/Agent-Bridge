mod analysis;
mod crux;
mod lantern_replay;
mod pinned;

use std::{
    collections::HashMap,
    fs::File,
    io::{self, BufReader, Seek, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::{Compression, write::GzEncoder};
use rmcp::model::{CallToolResult, ContentBlock};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

use crate::{
    chrome::Connection,
    tools::{ToolError, ToolResult},
};

use super::{
    Page, browser_error,
    navigation::{self, Completion, NavigateArgs, PendingDialog},
    output, required,
};

// Use the same categories as the installed DevTools MCP trace recorder.
const CATEGORIES: &[&str] = &[
    "blink.console",
    "blink.user_timing",
    "loading",
    "devtools.timeline",
    "disabled-by-default-devtools.target-rundown",
    "disabled-by-default-devtools.timeline.frame",
    "disabled-by-default-devtools.timeline.stack",
    "disabled-by-default-devtools.timeline",
    "disabled-by-default-devtools.v8-source-rundown-sources",
    "disabled-by-default-devtools.v8-source-rundown",
    "disabled-by-default-layout_shift.debug",
    "disabled-by-default-v8.inspector",
    "disabled-by-default-v8.cpu_profiler.hires",
    "disabled-by-default-lighthouse",
    "v8.execute",
    "v8",
    "cppgc",
    "navigation",
    "rail",
    "disabled-by-default-v8.cpu_profiler",
    "disabled-by-default-devtools.screenshot",
];

#[derive(Default)]
pub(super) struct State {
    active: Option<Recording>,
    last: Option<analysis::Report>,
    parser: Option<pinned::Parser>,
}

struct Recording {
    page_id: u64,
    target: String,
    frame: String,
    url: String,
    session: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Start {
    pub(super) page_id: f64,
    #[serde(default = "enabled")]
    reload: bool,
    #[serde(default = "enabled")]
    auto_stop: bool,
    #[serde(default)]
    ignore_cache: bool,
    file_path: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Stop {
    pub(super) page_id: f64,
    file_path: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Analyze {
    pub(super) page_id: f64,
    insight_set_id: String,
    insight_name: String,
}

fn enabled() -> bool {
    true
}

impl State {
    pub(super) fn new(root: &Path, allow_node_trace_processor: bool) -> Self {
        Self {
            // Hybrid only delegates the separately advertised Lighthouse tool.
            parser: allow_node_trace_processor
                .then(|| pinned::Parser::installed(root))
                .flatten(),
            ..Self::default()
        }
    }

    pub(super) fn reset(&mut self) {
        self.active = None;
        self.last = None;
    }

    pub(super) fn is_recording(&self) -> bool {
        self.active.is_some()
    }

    pub(super) async fn start(
        &mut self,
        connection: &mut Connection,
        page: &Page,
        dialogs: &mut HashMap<String, PendingDialog>,
        args: Start,
    ) -> ToolResult<CallToolResult> {
        validate_output(args.file_path.as_deref())?;
        if self.active.is_some() {
            return Ok(text(
                "Error: a performance trace is already running. Use performance_stop_trace to stop it. Only one trace can be running at any given time.",
            ));
        }
        if args.reload {
            NavigateArgs::for_new_page(page.url.clone(), Some(25_000)).validate()?;
            load(connection, page, "about:blank", dialogs).await?;
        }
        let recording = Recording::start(connection, page).await?;
        if args.reload
            && let Err(error) = recording
                .reload(connection, page, args.ignore_cache, dialogs)
                .await
        {
            recording.discard(connection).await;
            return Err(error);
        }
        if args.auto_stop {
            sleep(Duration::from_secs(5)).await;
            return self
                .finish(connection, recording, args.file_path.as_deref())
                .await;
        }
        self.active = Some(recording);
        Ok(text(
            "The performance trace is being recorded. Use performance_stop_trace to stop it.",
        ))
    }

    pub(super) async fn stop(
        &mut self,
        connection: &mut Connection,
        page: &Page,
        args: Stop,
    ) -> ToolResult<CallToolResult> {
        validate_output(args.file_path.as_deref())?;
        let Some(active) = &self.active else {
            return Ok(text(
                "Error: no active performance trace recording to stop.",
            ));
        };
        if active.target != page.target_id {
            return Ok(text(format!(
                "Error: the active performance trace is running on page {}, not on page {}. Pass pageId: {} to performance_stop_trace to stop it.",
                active.page_id, page.id, active.page_id
            )));
        }
        let recording = self.active.take().expect("validated trace ownership");
        self.finish(connection, recording, args.file_path.as_deref())
            .await
    }

    pub(super) async fn prune(&mut self, connection: &mut Connection, open: impl Fn(&str) -> bool) {
        if self
            .active
            .as_ref()
            .is_some_and(|trace| !open(&trace.target))
            && let Some(trace) = self.active.take()
        {
            trace.discard(connection).await;
        }
    }

    pub(super) fn analyze(&self, args: Analyze) -> CallToolResult {
        let Some(report) = &self.last else {
            return text(
                "No recorded traces found. Record a performance trace so you have Insights to analyze.",
            );
        };
        match report.insight(&args.insight_set_id, &args.insight_name) {
            Ok(detail) => response(json!({"traceInsight":detail}), detail),
            Err(error) => response(json!({"error":error}), error),
        }
    }

    async fn finish(
        &mut self,
        connection: &mut Connection,
        recording: Recording,
        path: Option<&Path>,
    ) -> ToolResult<CallToolResult> {
        let (mut trace, partial) = recording.stop(connection).await?;
        let mut lines = Vec::new();
        if let Some(path) = path {
            let gzip = path.extension().is_some_and(|extension| extension == "gz");
            let mut staged = output::create(path, if gzip { "gz" } else { "json" })?;
            if gzip {
                let mut encoder = GzEncoder::new(staged.writer(), Compression::default());
                io::copy(&mut trace, &mut encoder).map_err(ToolError::io)?;
                encoder.finish().map_err(ToolError::io)?;
            } else {
                io::copy(&mut trace, staged.writer()).map_err(ToolError::io)?;
            }
            lines.push(format!(
                "The raw trace data was saved to {}.",
                staged.canonical_path().display()
            ));
            staged.finish()?;
            trace.rewind().map_err(ToolError::io)?;
        }
        let mut report = analysis::Report::read(
            BufReader::new(&mut trace),
            &recording.frame,
            &recording.url,
            partial,
        )?;
        if !partial {
            if let Some(parser) = &self.parser {
                trace.rewind().map_err(ToolError::io)?;
                match parser.analyze(trace, &recording.frame).await {
                    Ok(sets) => report.add_pinned(sets),
                    Err(reason) => lines.push(format!(
                        "Extended Performance Insights unavailable: {reason}"
                    )),
                }
            } else {
                lines.push("Some extended Performance Insights are unavailable in the current trace backend.".into());
            }
        }
        report.load_crux().await;
        let summary = report.summary();
        let insights = report.available_insights();
        lines.push("The performance trace has been stopped.".into());
        lines.push(summary.clone());
        self.last = Some(report);
        Ok(response(
            json!({"traceSummary":summary, "traceInsights":insights}),
            lines.join("\n"),
        ))
    }
}

#[cfg(test)]
pub(super) struct NativeTraceEvidence {
    pub insights: Vec<Result<String, String>>,
    pub inline_duplicate_findings: Vec<(String, usize)>,
}

#[cfg(test)]
pub(super) fn replay_lantern_graph(graph: Value) -> anyhow::Result<(f64, u64, u64)> {
    let estimates = serde_json::from_value::<lantern_replay::Input>(graph)?.replay()?;
    Ok((
        estimates.baseline_ms,
        estimates.fcp_savings_ms,
        estimates.lcp_savings_ms,
    ))
}

#[cfg(test)]
pub(super) fn inspect_native_trace(
    trace: impl io::Read,
    frame: &str,
    url: &str,
    set: &str,
    insights: &[&str],
) -> anyhow::Result<NativeTraceEvidence> {
    let report = analysis::Report::read(trace, frame, url, false)
        .map_err(|error| anyhow::anyhow!("{}", error.message()))?;
    Ok(NativeTraceEvidence {
        insights: insights
            .iter()
            .map(|insight| report.insight(set, insight))
            .collect(),
        inline_duplicate_findings: report.inline_duplicate_findings(set),
    })
}

impl Recording {
    async fn start(connection: &mut Connection, page: &Page) -> ToolResult<Self> {
        let session = connection.attach(&page.target_id).await?;
        let result = async {
            let tree = connection
                .send("Page.getFrameTree", json!({}), Some(&session))
                .await?;
            let frame = required(&tree["frameTree"]["frame"], "id")?.to_owned();
            let mut categories = CATEGORIES.to_vec();
            categories.extend([
                "disabled-by-default-blink.debug",
                "disabled-by-default-devtools.timeline.invalidationTracking",
            ]);
            connection
                .send(
                    "Tracing.start",
                    json!({
                        "transferMode":"ReturnAsStream",
                        "traceConfig":{
                            "traceBufferSizeInKb":1_200_000,
                            "excludedCategories":["*"],
                            "includedCategories":categories
                        }
                    }),
                    Some(&session),
                )
                .await?;
            Ok::<_, ToolError>(frame)
        }
        .await;
        let frame = match result {
            Ok(frame) => frame,
            Err(error) => {
                let _ = connection.detach(&session).await;
                return Err(error);
            }
        };
        Ok(Self {
            page_id: page.id,
            target: page.target_id.clone(),
            url: page.url.clone(),
            frame,
            session,
        })
    }

    async fn reload(
        &self,
        connection: &mut Connection,
        page: &Page,
        ignore_cache: bool,
        dialogs: &mut HashMap<String, PendingDialog>,
    ) -> ToolResult<()> {
        if ignore_cache {
            connection
                .send("Network.enable", json!({}), Some(&self.session))
                .await?;
            connection
                .send(
                    "Network.setCacheDisabled",
                    json!({"cacheDisabled":true}),
                    Some(&self.session),
                )
                .await?;
        }
        let result = load(connection, page, &page.url, dialogs).await;
        if ignore_cache {
            let restore = connection
                .send(
                    "Network.setCacheDisabled",
                    json!({"cacheDisabled":false}),
                    Some(&self.session),
                )
                .await;
            result?;
            restore?;
            return Ok(());
        }
        result
    }

    async fn discard(&self, connection: &mut Connection) {
        if let Ok(Ok((stream, _))) = timeout(Duration::from_secs(4), self.end(connection)).await {
            let _ = timeout(
                Duration::from_secs(2),
                connection.send("IO.close", json!({"handle":stream}), Some(&self.session)),
            )
            .await;
        }
        let _ = connection.detach(&self.session).await;
    }

    async fn stop(&self, connection: &mut Connection) -> ToolResult<(File, bool)> {
        let result = timeout(Duration::from_secs(45), async {
            let (stream, partial) = self.end(connection).await?;
            let result = self.read_stream(connection, &stream).await;
            let _ = connection
                .send("IO.close", json!({"handle":stream}), Some(&self.session))
                .await;
            Ok::<_, ToolError>((result?, partial))
        })
        .await
        .unwrap_or_else(|_| {
            Err(ToolError::new(
                "COMMAND_TIMEOUT",
                "Chrome performance trace did not finish",
            ))
        });
        let detached = connection.detach(&self.session).await;
        let trace = result?;
        detached?;
        Ok(trace)
    }

    async fn end(&self, connection: &mut Connection) -> ToolResult<(String, bool)> {
        let id = connection
            .request("Tracing.end", json!({}), Some(&self.session))
            .await?;
        let mut acknowledged = false;
        let mut completed = None;
        loop {
            let event = connection.receive().await?;
            if event["id"] == id {
                Connection::response(event)?;
                acknowledged = true;
            } else if event["method"] == "Tracing.tracingComplete"
                && (event["sessionId"] == self.session || event["sessionId"].is_null())
            {
                let data = &event["params"];
                completed = Some((
                    required(data, "stream")?.to_owned(),
                    data["dataLossOccurred"] == true,
                ));
            }
            if acknowledged && let Some(result) = completed {
                return Ok(result);
            }
        }
    }

    async fn read_stream(&self, connection: &mut Connection, stream: &str) -> ToolResult<File> {
        let mut file = tempfile::tempfile().map_err(ToolError::io)?;
        loop {
            let reply = connection
                .send(
                    "IO.read",
                    json!({"handle":stream,"size":262144}),
                    Some(&self.session),
                )
                .await?;
            let data = required(&reply, "data")?;
            if reply["base64Encoded"] == true {
                let bytes = STANDARD
                    .decode(data)
                    .map_err(|_| browser_error("Chrome returned invalid trace data"))?;
                file.write_all(&bytes).map_err(ToolError::io)?;
            } else {
                file.write_all(data.as_bytes()).map_err(ToolError::io)?;
            }
            if reply["eof"] == true {
                break;
            }
            if data.is_empty() {
                return Err(browser_error(
                    "Chrome returned an incomplete performance trace",
                ));
            }
        }
        file.rewind().map_err(ToolError::io)?;
        Ok(file)
    }
}

async fn load(
    connection: &mut Connection,
    page: &Page,
    url: &str,
    dialogs: &mut HashMap<String, PendingDialog>,
) -> ToolResult<()> {
    let args = NavigateArgs::for_new_page(url.into(), Some(25_000));
    args.validate()?;
    match navigation::navigate(connection, &page.target_id, &args).await? {
        Completion::Loaded | Completion::BeforeUnloadAccepted => Ok(()),
        Completion::BeforeUnloadDismissed => {
            Err(browser_error("Chrome canceled navigation during the trace"))
        }
        Completion::Blocked(dialog) => {
            dialogs.insert(page.target_id.clone(), dialog);
            Err(browser_error(
                "Call handle_dialog for this tab before starting the trace",
            ))
        }
    }
}

fn validate_output(path: Option<&Path>) -> ToolResult<()> {
    path.map(output::check).transpose().map(drop)
}

fn text(message: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(message.into())])
}

fn response(data: Value, message: String) -> CallToolResult {
    let mut result = CallToolResult::structured(data);
    result.content = vec![ContentBlock::text(message)];
    result
}
