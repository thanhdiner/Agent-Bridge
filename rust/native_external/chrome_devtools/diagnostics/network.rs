use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use rmcp::model::{CallToolResult, ContentBlock};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::time::timeout;

use crate::{
    chrome::Connection,
    tools::{ToolError, ToolResult},
};

use super::super::{browser_error, output};
use super::{History, Pagination, Tab, response};

const TYPES: &[&str] = &[
    "document",
    "stylesheet",
    "image",
    "media",
    "font",
    "script",
    "texttrack",
    "xhr",
    "fetch",
    "prefetch",
    "eventsource",
    "manifest",
    "signedexchange",
    "ping",
    "cspviolationreport",
    "preflight",
    "fedcm",
    "other",
];
const BODY_CONTEXT_LIMIT: usize = 10_000;
const MAX_PENDING_HEADERS: usize = 1_024;
const BODY_TIMEOUT: Duration = Duration::from_secs(5);

type Headers = Map<String, Value>;

#[cfg(test)]
#[test]
fn navigation_retains_one_request_when_frame_moves_to_an_oopif_session() {
    let mut requests = Requests::new("main", "main-loader", true);
    let start = json!({
        "requestId":"subframe-loader","loaderId":"subframe-loader",
        "frameId":"subframe","type":"Document","timestamp":1,
        "request":{"method":"GET","url":"https://child.test"}
    });
    requests.observe("parent", "Network.requestWillBeSent", &start);
    requests.observe("oopif", "Network.requestWillBeSent", &start);
    requests.observe(
        "oopif",
        "Network.responseReceived",
        &json!({
            "requestId":"subframe-loader","type":"Document","response":{"status":200}
        }),
    );
    requests.observe(
        "oopif",
        "Network.loadingFinished",
        &json!({
            "requestId":"subframe-loader","timestamp":2
        }),
    );
    let captured: Vec<_> = requests.playwright_records(false).collect();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].session, "oopif");
    assert_eq!(captured[0].status_code(), Some(200));
    assert!(captured[0].finished);
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::native_external::chrome_devtools) struct List {
    pub(super) page_id: f64,
    page_idx: Option<f64>,
    page_size: Option<f64>,
    #[serde(default)]
    resource_types: Vec<String>,
    #[serde(default)]
    include_preserved_requests: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::native_external::chrome_devtools) struct Get {
    pub(super) page_id: f64,
    reqid: Option<f64>,
    request_file_path: Option<PathBuf>,
    response_file_path: Option<PathBuf>,
}

#[derive(Clone)]
pub(super) struct Request {
    pub(super) id: u64,
    chrome_id: String,
    session: String,
    pub(super) method: String,
    pub(super) url: String,
    pub(super) kind: String,
    pub(super) headers: Headers,
    saw_extra_headers: bool,
    pub(super) has_body: bool,
    request_body: Option<String>,
    body_entries: Vec<String>,
    status: Option<String>,
    status_text: String,
    pub(super) response_headers: Headers,
    pub(super) failure: Option<String>,
    pub(super) finished: bool,
    started_at: Option<f64>,
    pub(super) duration_ms: Option<u64>,
    redirected: bool,
    ancestors: Vec<u64>,
}

pub(super) struct Requests {
    history: History<Request>,
    active: HashMap<String, u64>,
    pending_headers: HashMap<String, Headers>,
    frame: String,
    navigation_index: u64,
}

impl Requests {
    pub(super) fn new(frame: &str, loader: &str, playwright: bool) -> Self {
        Self {
            history: History::new(loader, playwright),
            active: HashMap::new(),
            pending_headers: HashMap::new(),
            frame: frame.into(),
            navigation_index: 0,
        }
    }

    pub(super) fn committed(&mut self, frame: &str, loader: &str) {
        frame.clone_into(&mut self.frame);
        self.begin_navigation(loader);
    }

    fn begin_navigation(&mut self, loader: &str) {
        if !loader.is_empty() && self.history.loader != loader {
            self.navigation_index = self.history.next_id.saturating_sub(1);
            self.history.navigate(loader);
        }
    }

    pub(super) fn playwright_records(&self, all: bool) -> impl Iterator<Item = &Request> {
        self.history
            .entries(true)
            .filter(move |request| all || request.id > self.navigation_index)
    }

    pub(super) fn playwright_record(&self, index: u64) -> Option<&Request> {
        self.history.find(|request| request.id == index)
    }

    pub(super) fn observe(&mut self, session: &str, method: &str, params: &Value) {
        let Some(chrome_id) = params["requestId"].as_str() else {
            return;
        };
        // Chromium can start a navigation on the parent session and complete
        // it on the new OOPIF session. The loader/request ID survives that swap.
        let navigation = params["loaderId"] == chrome_id || self.active.contains_key(chrome_id);
        let key = if navigation {
            chrome_id.to_owned()
        } else {
            format!("{session}\0{chrome_id}")
        };
        match method {
            "Network.requestWillBeSent" => self.started(key, session, chrome_id, params),
            "Network.requestWillBeSentExtraInfo" => {
                let headers = parse_headers(&params["headers"]);
                if let Some(entry) = self.current(&key)
                    && !entry.saw_extra_headers
                {
                    entry.headers.extend(headers);
                    entry.saw_extra_headers = true;
                } else if self.pending_headers.len() < MAX_PENDING_HEADERS {
                    self.pending_headers.insert(key, headers);
                }
            }
            "Network.responseReceived" => {
                if let Some(entry) = self.current(&key) {
                    entry.receive(&params["response"]);
                    entry.session = session.to_owned();
                    entry.kind = resource_type(&params["type"]);
                }
            }
            "Network.responseReceivedExtraInfo" => {
                if let Some(entry) = self.current(&key) {
                    entry
                        .response_headers
                        .extend(parse_headers(&params["headers"]));
                    if entry.status.is_none() {
                        entry.status = params["statusCode"]
                            .as_i64()
                            .map(|status| status.to_string());
                    }
                }
            }
            "Network.loadingFinished" | "Network.loadingFailed" => {
                if let Some(entry) = self.current(&key) {
                    entry.finished = true;
                    entry.session = session.to_owned();
                    entry.duration_ms = entry
                        .started_at
                        .zip(params["timestamp"].as_f64())
                        .map(|(start, end)| ((end - start) * 1000.0).round().max(0.0) as u64);
                    entry.failure = params["errorText"].as_str().map(str::to_owned);
                }
                self.active.remove(&key);
                self.pending_headers.remove(&key);
            }
            _ => {}
        }
    }

    fn current(&mut self, key: &str) -> Option<&mut Request> {
        let id = self.active.get(key)?;
        self.history
            .documents
            .iter_mut()
            .rev()
            .flatten()
            .find(|record| record.id == *id)
    }

    fn started(&mut self, key: String, session: &str, chrome_id: &str, params: &Value) {
        let request = &params["request"];
        let (Some(method), Some(url)) = (request["method"].as_str(), request["url"].as_str())
        else {
            return;
        };
        let mut ancestors = Vec::new();
        if let Some(previous) = self.current(&key)
            && params["redirectResponse"].is_object()
        {
            previous.receive(&params["redirectResponse"]);
            previous.finished = true;
            previous.redirected = true;
            ancestors.extend(previous.ancestors.iter().copied());
            ancestors.push(previous.id);
        }
        if params["redirectResponse"].is_null() && self.current(&key).is_some() {
            return;
        }
        if params["frameId"] == self.frame
            && params["type"] == "Document"
            && let Some(loader) = params["loaderId"].as_str()
        {
            self.begin_navigation(loader);
        }
        if self.active.len() >= super::MAX_RECORDS_PER_NAVIGATION {
            self.active.retain(|_, id| {
                id.saturating_add(super::MAX_RECORDS_PER_NAVIGATION as u64) > self.history.next_id
            });
        }
        let next_id = self.history.next_id;
        let extra = self.pending_headers.remove(&key);
        let mut headers = parse_headers(&request["headers"]);
        if let Some(extra) = &extra {
            headers.extend(extra.clone());
        }
        self.history.push(|id| Request {
            id,
            chrome_id: chrome_id.to_owned(),
            session: session.to_owned(),
            method: method.to_owned(),
            url: format!(
                "{url}{}",
                request["urlFragment"].as_str().unwrap_or_default()
            ),
            kind: resource_type(&params["type"]),
            headers,
            saw_extra_headers: extra.is_some(),
            has_body: request["hasPostData"] == true || request["postData"].is_string(),
            request_body: request["postData"].as_str().map(str::to_owned),
            body_entries: request["postDataEntries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| item["bytes"].as_str().map(str::to_owned))
                .collect(),
            status: None,
            status_text: String::new(),
            started_at: params["timestamp"].as_f64(),
            duration_ms: None,
            response_headers: Headers::new(),
            failure: None,
            finished: false,
            redirected: false,
            ancestors,
        });
        self.active.insert(key, next_id);
    }
}

impl Request {
    pub(super) fn status_code(&self) -> Option<u16> {
        self.status.as_deref()?.parse().ok()
    }

    pub(super) fn status_line(&self) -> Option<String> {
        if let Some(status) = self.status_code() {
            return Some(
                format!("[{status}] {}", self.status_text)
                    .trim_end()
                    .to_owned(),
            );
        }
        self.failure
            .as_ref()
            .map(|failure| format!("[FAILED] {failure}"))
    }

    fn receive(&mut self, response: &Value) {
        let mut headers = parse_headers(&response["headers"]);
        headers.append(&mut self.response_headers);
        self.response_headers = headers;
        self.status_text = response["statusText"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        self.status = response["status"]
            .as_i64()
            .map(|status| status.to_string())
            .or(self.status.take());
    }

    fn summary(&self) -> Value {
        let status = self
            .status
            .as_deref()
            .or(self.failure.as_deref())
            .unwrap_or("pending");
        json!({"requestId":self.id,"method":self.method,"url":self.url,"status":status,"selectedInDevToolsUI":false})
    }
}

impl List {
    pub(super) fn list(self, requests: &Requests) -> ToolResult<CallToolResult> {
        if self
            .resource_types
            .iter()
            .any(|kind| !TYPES.contains(&kind.as_str()))
        {
            return Err(ToolError::invalid("Unknown network resource type"));
        }
        let records = requests
            .history
            .entries(self.include_preserved_requests)
            .filter(|record| {
                self.resource_types.is_empty() || self.resource_types.contains(&record.kind)
            })
            .map(Request::summary)
            .collect::<Vec<_>>();
        Pagination {
            page_idx: self.page_idx,
            page_size: self.page_size,
        }
        .response(
            "Network requests",
            "networkRequests",
            "No requests found.",
            &records,
            summary_text,
        )
    }
}

impl Get {
    pub(super) async fn get(
        self,
        connection: &mut Connection,
        tab: &Tab,
    ) -> ToolResult<CallToolResult> {
        for path in self
            .request_file_path
            .iter()
            .chain(&self.response_file_path)
        {
            output::check(path)?;
        }
        let Some(id) = self.reqid.filter(|id| *id != 0.0) else {
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                "Nothing is currently selected in the DevTools Network panel.",
            )]));
        };
        let record = || {
            tab.state
                .lock()
                .expect("diagnostic state")
                .requests
                .history
                .find(|record| record.id as f64 == id)
                .cloned()
        };
        let mut request =
            record().ok_or_else(|| browser_error("Request not found for selected page"))?;
        let timed_out = if request.status.is_some() && !request.finished {
            timeout(BODY_TIMEOUT, async {
                while let Some(current) = record() {
                    if current.finished {
                        break;
                    }
                    connection.receive().await?;
                }
                Ok::<_, ToolError>(())
            })
            .await
            .is_err()
        } else {
            false
        };
        if let Some(updated) = record() {
            request = updated;
        }
        let mut data = request.summary();
        data["requestHeaders"] = json!(request.headers);
        if request.has_body {
            let body = request_payload(connection, &request).await;
            store_body(
                &mut data,
                body,
                self.request_file_path.as_deref(),
                Payload::Request,
            )?;
        }
        if request.status.is_some() {
            data["responseHeaders"] = json!(request.response_headers);
            if timed_out {
                data["responseBody"] = json!(
                    "<Response body not available: the response did not finish loading within 5000 ms>"
                );
            } else {
                let body = response_payload(connection, &request).await;
                store_body(
                    &mut data,
                    body,
                    self.response_file_path.as_deref(),
                    Payload::Response,
                )?;
            }
        }
        if let Some(failure) = &request.failure {
            data["failure"] = json!(failure);
        }
        let chain = {
            let state = tab.state.lock().expect("diagnostic state");
            request
                .ancestors
                .iter()
                .rev()
                .filter_map(|id| {
                    state
                        .requests
                        .history
                        .find(|request| request.id == *id)
                        .map(Request::summary)
                })
                .collect::<Vec<_>>()
        };
        if !chain.is_empty() {
            data["redirectChain"] = json!(chain);
        }
        let text = detail_text(&data);
        Ok(response(json!({"networkRequest":data}), text))
    }
}

#[derive(Clone, Copy)]
enum Payload {
    Request,
    Response,
}

fn store_body(
    data: &mut Value,
    content: Option<Vec<u8>>,
    path: Option<&Path>,
    kind: Payload,
) -> ToolResult<()> {
    let (field, file_field, ext, missing) = match kind {
        Payload::Request => (
            "requestBody",
            "requestBodyFilePath",
            "network-request",
            "<Request body not available anymore>",
        ),
        Payload::Response => (
            "responseBody",
            "responseBodyFilePath",
            "network-response",
            if path.is_some() {
                "<Response body not available anymore>"
            } else {
                "<not available anymore>"
            },
        ),
    };
    let Some(bytes) = content else {
        data[field] = json!(missing);
        return Ok(());
    };
    if let Some(path) = path {
        let mut file = output::create(path, ext)?;
        file.write(&bytes)?;
        data[file_field] = json!(file.canonical_path());
        file.finish()?;
    } else {
        let value = match std::str::from_utf8(&bytes) {
            Ok("") if matches!(kind, Payload::Response) => "<empty response>".into(),
            Ok(text) => bounded_text(text, BODY_CONTEXT_LIMIT, "... <truncated>"),
            Err(_) => "<binary data>".into(),
        };
        data[field] = json!(value);
    }
    Ok(())
}

pub(super) async fn request_payload(
    connection: &mut Connection,
    request: &Request,
) -> Option<Vec<u8>> {
    if !request.body_entries.is_empty() {
        let entries = request
            .body_entries
            .iter()
            .map(|bytes| STANDARD.decode(bytes))
            .collect::<Result<Vec<_>, _>>();
        if let Ok(entries) = entries {
            return Some(entries.concat());
        }
    }
    if let Some(body) = &request.request_body {
        return Some(body.as_bytes().to_vec());
    }
    if request.redirected {
        return None;
    }
    let reply = timeout(
        BODY_TIMEOUT,
        connection.send(
            "Network.getRequestPostData",
            json!({"requestId":request.chrome_id}),
            Some(&request.session),
        ),
    )
    .await
    .ok()?
    .ok()?;
    Some(reply["postData"].as_str()?.as_bytes().to_vec())
}

pub(super) async fn response_payload(
    connection: &mut Connection,
    request: &Request,
) -> Option<Vec<u8>> {
    if request.redirected {
        return None;
    }
    let reply = timeout(
        BODY_TIMEOUT,
        connection.send(
            "Network.getResponseBody",
            json!({"requestId":request.chrome_id}),
            Some(&request.session),
        ),
    )
    .await
    .ok()?
    .ok()?;
    let body = reply["body"].as_str()?;
    if reply["base64Encoded"] == true {
        STANDARD.decode(body).ok()
    } else {
        Some(body.as_bytes().to_vec())
    }
}

fn parse_headers(value: &Value) -> Headers {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.to_ascii_lowercase(), value.clone()))
        .collect()
}

fn resource_type(raw: &Value) -> String {
    let kind = raw.as_str().unwrap_or("other").to_ascii_lowercase();
    if TYPES.contains(&kind.as_str()) {
        kind
    } else {
        "other".into()
    }
}

fn bounded_text(text: &str, limit: usize, suffix: &str) -> String {
    if text.chars().take(limit + 1).count() <= limit {
        return text.into();
    }
    let available = limit.saturating_sub(suffix.chars().count());
    let end = text
        .char_indices()
        .nth(available)
        .map_or(text.len(), |(index, _)| index);
    format!("{}{suffix}", &text[..end])
}

fn summary_text(request: &Value) -> String {
    let text = |key: &str| request[key].as_str().unwrap_or_default();
    format!(
        "reqid={} {} {} [{}]",
        request["requestId"],
        text("method"),
        bounded_text(text("url"), 256, "…"),
        text("status")
    )
}

fn detail_text(request: &Value) -> String {
    let text = |key: &str| request[key].as_str().unwrap_or_default();
    let mut lines = vec![
        format!("## Request {}", text("url")),
        format!("Status: {}", text("status")),
    ];
    for (label, headers, body, file) in [
        (
            "Request",
            "requestHeaders",
            "requestBody",
            "requestBodyFilePath",
        ),
        (
            "Response",
            "responseHeaders",
            "responseBody",
            "responseBodyFilePath",
        ),
    ] {
        if let Some(headers) = request[headers].as_object() {
            lines.push(format!("### {label} Headers"));
            lines.extend(
                headers.iter().map(|(name, value)| {
                    format!("- {name}:{}", value.as_str().unwrap_or_default())
                }),
            );
        }
        if let Some(body) = request[body].as_str() {
            lines.push(format!("### {label} Body"));
            lines.push(body.into());
        } else if let Some(path) = request[file].as_str() {
            lines.push(format!("### {label} Body"));
            lines.push(format!("Saved to {path}."));
        }
    }
    if let Some(failure) = request["failure"].as_str() {
        lines.push("### Request failed with".into());
        lines.push(failure.into());
    }
    if let Some(chain) = request["redirectChain"].as_array() {
        lines.push("### Redirect chain".into());
        lines.extend(
            chain
                .iter()
                .enumerate()
                .map(|(depth, hop)| format!("{}{}", "  ".repeat(depth), summary_text(hop))),
        );
    }
    lines.join("\n")
}
