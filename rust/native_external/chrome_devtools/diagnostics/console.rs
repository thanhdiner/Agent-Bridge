use std::time::Duration;

use rmcp::model::CallToolResult;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::{
    chrome::Connection,
    tools::{ToolError, ToolResult},
};

use super::{History, Pagination, response};

const TYPES: &[&str] = &[
    "log",
    "debug",
    "info",
    "error",
    "warn",
    "dir",
    "dirxml",
    "table",
    "trace",
    "clear",
    "startGroup",
    "startGroupCollapsed",
    "endGroup",
    "assert",
    "profile",
    "profileEnd",
    "count",
    "timeEnd",
    "verbose",
    "issue",
];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::native_external::chrome_devtools) struct List {
    pub(super) page_id: f64,
    page_size: Option<f64>,
    page_idx: Option<f64>,
    #[serde(default)]
    types: Vec<String>,
    #[serde(default)]
    include_preserved_messages: bool,
    #[serde(default)]
    include_stack_traces: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::native_external::chrome_devtools) struct Get {
    pub(super) page_id: f64,
    pub(super) msgid: f64,
}

#[derive(Clone)]
pub(super) struct Message {
    pub(super) id: u64,
    pub(super) kind: String,
    text: String,
    args: Vec<Value>,
    stack: Value,
    location: Value,
    exception: Option<String>,
    session: String,
}

impl List {
    pub(super) fn list(self, history: &History<Message>) -> ToolResult<CallToolResult> {
        if self
            .types
            .iter()
            .any(|kind| !TYPES.contains(&kind.as_str()))
        {
            return Err(ToolError::invalid("Unknown console message type"));
        }
        let mut groups: Vec<(&Message, usize)> = Vec::new();
        for record in history
            .entries(self.include_preserved_messages)
            .filter(|record| self.types.is_empty() || self.types.contains(&record.kind))
        {
            if let Some((last, count)) = groups.last_mut()
                && last.kind == record.kind
                && last.text == record.text
                && last.args.len() == record.args.len()
            {
                *count += 1;
            } else {
                groups.push((record, 1));
            }
        }
        let entries = groups
            .into_iter()
            .map(|(record, count)| {
                let mut data = record.summary(self.include_stack_traces);
                if count > 1 {
                    data["count"] = json!(count);
                }
                data
            })
            .collect::<Vec<_>>();
        Pagination {
            page_size: self.page_size,
            page_idx: self.page_idx,
        }
        .response(
            "Console messages",
            "consoleMessages",
            "<no console messages found>",
            &entries,
            render_summary,
        )
    }
}

impl Message {
    pub(super) fn in_session(mut self, session: &str) -> Self {
        self.session = session.to_owned();
        self
    }

    pub(super) fn from_call(id: u64, params: &Value) -> Self {
        let kind = params["type"].as_str().unwrap_or("log");
        let args = params["args"].as_array().cloned().unwrap_or_default();
        let text = args.iter().map(arg_text).collect::<Vec<_>>().join(" ");
        Self {
            id,
            kind: if kind == "warning" { "warn" } else { kind }.to_owned(),
            text,
            args,
            stack: params["stackTrace"].clone(),
            location: params["stackTrace"]["callFrames"][0].clone(),
            exception: None,
            session: String::new(),
        }
    }

    pub(super) fn from_exception(id: u64, details: &Value) -> Self {
        let message = &details["exception"];
        let text = message["description"]
            .as_str()
            .and_then(|text| text.lines().next())
            .or_else(|| message["value"].as_str())
            .or_else(|| details["text"].as_str())
            .unwrap_or("Uncaught error");
        Self {
            id,
            kind: "error".into(),
            text: text.into(),
            args: Vec::new(),
            stack: details["stackTrace"].clone(),
            location: Value::Null,
            exception: Some(message["description"].as_str().unwrap_or(text).to_owned()),
            session: String::new(),
        }
    }

    pub(super) fn from_log(id: u64, entry: &Value) -> Self {
        let kind = match entry["level"].as_str() {
            Some("warning") => "warn",
            Some("verbose") => "debug",
            Some(kind) => kind,
            None => "log",
        };
        Self {
            id,
            kind: kind.to_owned(),
            text: entry["text"].as_str().unwrap_or_default().to_owned(),
            args: Vec::new(),
            stack: entry["stackTrace"].clone(),
            location: entry.clone(),
            exception: None,
            session: String::new(),
        }
    }

    pub(super) fn playwright_line(&self) -> String {
        if let Some(exception) = &self.exception {
            return exception.clone();
        }
        let kind = if self.kind == "warn" {
            "WARNING".to_owned()
        } else {
            self.kind.to_uppercase()
        };
        let url = self.location["url"].as_str().unwrap_or_default();
        let line = self.location["lineNumber"]
            .as_u64()
            .map_or(0, |line| line + 1);
        format!("[{kind}] {} @ {url}:{line}", self.text)
    }

    fn summary(&self, include_stack: bool) -> Value {
        let mut value =
            json!({"id":self.id,"type":self.kind,"text":self.text,"argsCount":self.args.len()});
        if include_stack && let Some(stack) = format_stack(&self.stack, false) {
            value["stackTrace"] = json!(stack);
        }
        value
    }

    pub(super) async fn detail(self, connection: &mut Connection) -> ToolResult<CallToolResult> {
        let mut args = Vec::with_capacity(self.args.len());
        let mut elapsed = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        for (index, arg) in self.args.iter().enumerate() {
            let value = if elapsed {
                format!("<error: Argument {index} is no longer available>")
            } else {
                match timeout(
                    deadline.saturating_duration_since(tokio::time::Instant::now()),
                    resolve_arg(connection, &self.session, arg, index),
                )
                .await
                {
                    Ok(result) => result,
                    Err(_) => {
                        elapsed = true;
                        format!("<error: Argument {index} is no longer available>")
                    }
                }
            };
            args.push(value);
        }
        let detail_text = if self.text.is_empty() && !args.is_empty() {
            args.remove(0)
        } else {
            self.text.clone()
        };
        let mut lines = vec![
            format!("ID: {}", self.id),
            format!("Message: {}> {detail_text}", self.kind),
        ];
        if !args.is_empty() {
            lines.push("### Arguments".into());
            lines.extend(
                args.iter()
                    .enumerate()
                    .map(|(idx, value)| format!("Arg #{idx}: {value}")),
            );
        }
        let mut data = self.summary(false);
        data["text"] = json!(detail_text);
        data["args"] = json!(args);
        if let Some(stack) = format_stack(&self.stack, true) {
            lines.push("### Stack trace".into());
            lines.push(stack.clone());
            data["stackTrace"] = json!(stack);
        }
        Ok(response(json!({"consoleMessage":data}), lines.join("\n")))
    }
}

async fn resolve_arg(
    connection: &mut Connection,
    session: &str,
    arg: &Value,
    index: usize,
) -> String {
    let kind = arg["type"].as_str().unwrap_or_default();
    let subtype = arg["subtype"].as_str().unwrap_or_default();
    if let Some(object) = arg["objectId"].as_str()
        && kind == "object"
        && !matches!(subtype, "error" | "node")
    {
        return match connection.send("Runtime.callFunctionOn", json!({
            "objectId":object, "functionDeclaration":"function () { return this; }", "returnByValue":true
        }), Some(session)).await {
            Ok(reply) if reply["result"].get("value").is_some() => reply["result"]["value"].to_string(),
            _ if arg["preview"].is_object() => arg["description"].as_str().map_or_else(|| arg_text(arg), str::to_owned),
            _ => format!("<error: Argument {index} is no longer available>"),
        };
    }
    arg["description"]
        .as_str()
        .filter(|_| arg.get("objectId").is_some())
        .map_or_else(|| arg_text(arg), str::to_owned)
}

fn arg_text(arg: &Value) -> String {
    if let Some(value) = arg.get("value") {
        return value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
    }
    if let Some(value) = arg["unserializableValue"].as_str() {
        return match value {
            "-0" => "0".into(),
            value if arg["type"] == "bigint" => value.trim_end_matches('n').into(),
            value => value.into(),
        };
    }
    let kind = arg["subtype"]
        .as_str()
        .or_else(|| arg["type"].as_str())
        .unwrap_or("undefined");
    if arg["objectId"].is_string() {
        if kind == "error"
            && let Some(description) = arg["description"].as_str()
        {
            return description.lines().next().unwrap_or_default().into();
        }
        let name = arg["className"].as_str().unwrap_or("undefined");
        return format!("[{kind} {name}]");
    }
    arg["description"].as_str().unwrap_or(kind).into()
}

fn format_stack(stack: &Value, detailed: bool) -> Option<String> {
    let mut trace = stack;
    let mut lines = Vec::new();
    while let Some(frames) = trace["callFrames"].as_array() {
        if !lines.is_empty() && !frames.is_empty() {
            let label = trace["description"].as_str().unwrap_or("async");
            let prefix = format!("--- {label} ");
            lines.push(format!(
                "{prefix}{}",
                "-".repeat(40usize.saturating_sub(prefix.len()))
            ));
        }
        for frame in frames {
            let name = frame["functionName"]
                .as_str()
                .filter(|name| !name.is_empty())
                .unwrap_or("<anonymous>");
            let url = frame["url"].as_str().unwrap_or_default();
            let line = frame["lineNumber"].as_u64().unwrap_or(0) + 1;
            let column = frame["columnNumber"].as_u64().unwrap_or(0) + 1;
            if url.is_empty() {
                lines.push(format!("at {name}"));
            } else {
                lines.push(format!("at {name} ({url}:{line}:{column})"));
            }
        }
        trace = &trace["parent"];
    }
    if lines.is_empty() {
        return None;
    }
    if lines.len() > 50 {
        let overflow = lines.len() - 50;
        lines.truncate(50);
        lines.push(format!("... and {overflow} more frames"));
    }
    if detailed {
        lines.push("Note: line and column numbers use 1-based indexing".into());
    }
    Some(lines.join("\n"))
}

fn render_summary(record: &Value) -> String {
    let mut line = format!(
        "msgid={} [{}] {} ({} args)",
        record["id"],
        record["type"].as_str().unwrap_or_default(),
        record["text"].as_str().unwrap_or_default(),
        record["argsCount"]
    );
    if let Some(count) = record["count"].as_u64() {
        line.push_str(&format!(" [{count} times]"));
    }
    if let Some(stack) = record["stackTrace"].as_str() {
        for frame in stack.lines() {
            line.push_str("\n  ");
            line.push_str(frame);
        }
    }
    line
}
