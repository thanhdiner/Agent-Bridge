use std::path::PathBuf;

use rmcp::model::{CallToolResult, ContentBlock};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{Duration, timeout};
use url::Url;

use crate::{
    chrome::Connection,
    files,
    tools::{ToolError, ToolResult},
};

use super::{browser_error, input::SETTLE_DOM, output, page, required, snapshot::Snapshots};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Args {
    pub(super) page_id: f64,
    function: Option<String>,
    source_path: Option<String>,
    #[serde(default)]
    format: Format,
    #[serde(default)]
    args: Vec<String>,
    file_path: Option<PathBuf>,
    dialog_action: Option<String>,
    wait_for_stable_dom: Option<bool>,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Format {
    #[default]
    Function,
    Script,
}

impl Args {
    pub(super) async fn evaluate(
        self,
        connection: &mut Connection,
        snapshots: &Snapshots,
        target: &str,
    ) -> ToolResult<CallToolResult> {
        if self.format == Format::Script && !self.args.is_empty() {
            return Err(ToolError::invalid(
                "args cannot be used when format is \"script\".",
            ));
        }
        let source = match (self.function.as_ref(), self.source_path.as_deref()) {
            (Some(function), None) => function.clone(),
            (None, Some(path)) => local_source(path)?,
            _ => {
                return Err(ToolError::invalid(
                    "Specify exactly one of function or sourcePath.",
                ));
            }
        };
        let mut file = self
            .file_path
            .as_deref()
            .map(|path| output::create(path, "json"))
            .transpose()?;
        let result = page::inspect(connection, target, async |connection, frames| {
            let root = frames
                .first()
                .ok_or_else(|| browser_error("Chrome returned no page frame"))?;
            let elements = self
                .args
                .iter()
                .map(|uid| snapshots.element(target, uid, frames))
                .collect::<ToolResult<Vec<_>>>()?;
            let frame = elements.first().map_or(root, |(frame, _)| *frame);
            if elements.iter().any(|(other, _)| other.id != frame.id) {
                return Err(ToolError::invalid(
                    "Elements from different frames can't be evaluated together.",
                ));
            }
            let mut evaluation = Evaluation {
                connection,
                session: &frame.session,
                root: &root.session,
                dialog_action: self.dialog_action.as_deref().unwrap_or("accept"),
                dialog_handled: false,
                running: false,
            };
            evaluation
                .command(&root.session, "Page.enable", json!({}))
                .await?;
            if frame.session != root.session {
                evaluation
                    .command(&frame.session, "Page.enable", json!({}))
                    .await?;
            }
            let context =
                page::main_context(evaluation.connection, &frame.session, &frame.id).await?;
            let mut arguments = Vec::with_capacity(elements.len());
            for (_, backend) in elements {
                let node = evaluation
                    .send(
                        "DOM.resolveNode",
                        json!({
                            "backendNodeId":backend, "executionContextId":context,
                            "objectGroup":"AgentBridge script"
                        }),
                    )
                    .await?;
                arguments.push(json!({"objectId":required(&node["object"], "objectId")?}));
            }
            evaluation.running = true;
            let returned = evaluation
                .run(context, &source, self.format, arguments)
                .await?;
            if self.wait_for_stable_dom.unwrap_or(true) {
                // A navigation can destroy the selected execution context while it settles.
                let _ = timeout(
                    Duration::from_secs(3),
                    evaluation.command(
                        &root.session,
                        "Runtime.evaluate",
                        json!({"expression":SETTLE_DOM,"awaitPromise":true}),
                    ),
                )
                .await;
            }
            Ok((returned, evaluation.dialog_handled))
        })
        .await?;
        let (value, dialog_handled) = result;
        let mut notice = if let Some(mut file) = file.take() {
            file.write(value.as_bytes())?;
            let notice = format!(
                "Script ran on page. Output saved to {}.",
                file.canonical_path().display()
            );
            file.finish()?;
            notice
        } else {
            format!("Script ran on page and returned:\n```json\n{value}\n```")
        };
        if dialog_handled {
            notice.push_str("\nHandled a JavaScript dialog.");
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(notice)]))
    }
}

fn local_source(path: &str) -> ToolResult<String> {
    let local_path = if path.starts_with("file:") {
        Url::parse(path)
            .ok()
            .and_then(|url| url.to_file_path().ok())
            .ok_or_else(|| ToolError::invalid("Invalid local script file URL"))?
    } else {
        PathBuf::from(path)
    };
    let pinned = output::open_input(&local_path)?;
    let bytes = files::read_bounded_file(&pinned.path, 8 * 1024 * 1024)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

struct Evaluation<'a> {
    connection: &'a mut Connection,
    root: &'a str,
    session: &'a str,
    dialog_action: &'a str,
    dialog_handled: bool,
    running: bool,
}

impl Evaluation<'_> {
    async fn run(
        &mut self,
        context: i64,
        source: &str,
        format: Format,
        arguments: Vec<Value>,
    ) -> ToolResult<String> {
        let expression = match format {
            Format::Function => {
                let trimmed = source.trim_end();
                format!("(\n{}\n)", trimmed.strip_suffix(';').unwrap_or(trimmed))
            }
            Format::Script => source.to_owned(),
        };
        let result = self
            .send(
                "Runtime.evaluate",
                json!({
                    "expression":expression, "contextId":context, "awaitPromise":true,
                    "objectGroup":"AgentBridge script", "userGesture":true
                }),
            )
            .await?;
        let value = script_result(&result)?;
        let mut arguments = arguments;
        let mut call = json!({
            "awaitPromise":true, "returnByValue":true, "userGesture":true,
            "objectGroup":"AgentBridge script"
        });
        match format {
            Format::Function => {
                call["objectId"] = json!(required(value, "objectId")?);
                call["functionDeclaration"] = json!(INVOKE_FUNCTION);
            }
            Format::Script => {
                call["executionContextId"] = json!(context);
                call["functionDeclaration"] =
                    json!("function (value) { return JSON.stringify(value); }");
                arguments.push(remote_argument(value));
            }
        }
        call["arguments"] = json!(arguments);
        let reply = self.send("Runtime.callFunctionOn", call).await?;
        Ok(script_result(&reply)?["value"]
            .as_str()
            .unwrap_or("undefined")
            .to_owned())
    }

    async fn send(&mut self, method: &str, params: Value) -> ToolResult<Value> {
        self.command(self.session, method, params).await
    }

    async fn command(&mut self, session: &str, method: &str, params: Value) -> ToolResult<Value> {
        let request = self
            .connection
            .request(method, params, Some(session))
            .await?;
        let mut reply = None;
        let mut dialogs = Vec::new();
        loop {
            let event = self.connection.receive().await?;
            if event["id"] == request {
                reply = Some(Connection::response(event)?);
            } else if let Some(index) = dialogs.iter().position(|id| event["id"] == *id) {
                dialogs.swap_remove(index);
                Connection::response(event)?;
                self.dialog_handled = true;
            } else if event["method"] == "Page.javascriptDialogOpening" {
                let dialog_session = required(&event, "sessionId")?;
                if dialog_session == self.root || dialog_session == self.session {
                    if !self.running {
                        return Err(browser_error(
                            "Call handle_dialog before evaluating this page",
                        ));
                    }
                    let mut params = json!({"accept":self.dialog_action != "dismiss"});
                    if event["params"]["type"] == "prompt"
                        && !matches!(self.dialog_action, "accept" | "dismiss")
                    {
                        params["promptText"] = json!(self.dialog_action);
                    }
                    dialogs.push(
                        self.connection
                            .request("Page.handleJavaScriptDialog", params, Some(dialog_session))
                            .await?,
                    );
                }
            }
            if dialogs.is_empty()
                && let Some(reply) = reply
            {
                return Ok(reply);
            }
        }
    }
}

pub(super) fn script_result(reply: &Value) -> ToolResult<&Value> {
    if let Some(exception) = reply.get("exceptionDetails") {
        let message = exception["exception"]["description"]
            .as_str()
            .or_else(|| exception["exception"]["value"].as_str())
            .or_else(|| exception["text"].as_str());
        return Err(browser_error(
            message.unwrap_or("Chrome could not evaluate the script"),
        ));
    }
    Ok(&reply["result"])
}

fn remote_argument(value: &Value) -> Value {
    for key in ["objectId", "unserializableValue", "value"] {
        if let Some(value) = value.get(key) {
            return json!({(key):value});
        }
    }
    json!({})
}

const INVOKE_FUNCTION: &str = r#"async function (...args) {
    try {
        return JSON.stringify(await this(...args));
    } catch (err) {
        if (err instanceof Error || (err && typeof err === "object" && typeof err.message === "string")) {
            throw err;
        }
        let message;
        try {
            message = err !== null && typeof err === "object" ? JSON.stringify(err) : String(err);
        } catch {
            message = String(err);
        }
        throw new Error(message);
    }
}"#;
