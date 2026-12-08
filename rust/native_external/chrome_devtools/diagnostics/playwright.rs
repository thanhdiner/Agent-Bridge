use std::{fmt::Write, time::Duration};

use regex::Regex;
use serde::Deserialize;
use tokio::time::timeout;

use crate::{
    chrome::Connection,
    tools::{ToolError, ToolResult},
};

use super::{
    Tab,
    network::{Request, request_payload, response_payload},
};

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(in crate::native_external) enum LogLevel {
    Error,
    Warning,
    #[default]
    Info,
    Debug,
}

impl LogLevel {
    fn severity(kind: &str) -> u8 {
        match kind {
            "error" | "assert" => 0,
            "warn" => 1,
            "count" | "dir" | "dirxml" | "info" | "log" | "table" | "time" | "timeEnd" => 2,
            _ => 3,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(in crate::native_external) enum Part {
    RequestHeaders,
    RequestBody,
    ResponseHeaders,
    ResponseBody,
}

pub(in crate::native_external) enum Query {
    Console {
        level: LogLevel,
        all: bool,
    },
    Requests {
        include_static: bool,
        filter: Option<Regex>,
        all: bool,
    },
    Request {
        index: u64,
        part: Option<Part>,
    },
}

pub(in crate::native_external) enum Report {
    Text(&'static str, String),
    Binary(Vec<u8>, &'static str),
    Empty,
}

impl Query {
    pub(in crate::native_external::chrome_devtools) async fn run(
        self,
        connection: &mut Connection,
        tab: &Tab,
    ) -> ToolResult<Report> {
        match self {
            Self::Console { level, all } => {
                let state = tab.state.lock().expect("diagnostic state");
                let mut counts = [0; 3];
                let mut messages = Vec::new();
                for message in state.console.entries(all) {
                    counts[0] += 1;
                    counts[1] += usize::from(message.kind == "error");
                    counts[2] += usize::from(message.kind == "warn");
                    if LogLevel::severity(&message.kind) <= level as u8 {
                        messages.push(message.playwright_line());
                    }
                }
                let [total, errors, warnings] = counts;
                let mut text =
                    format!("Total messages: {total} (Errors: {errors}, Warnings: {warnings})\n");
                if messages.len() != total {
                    let _ = writeln!(
                        text,
                        "Returning {} messages for level \"{}\"",
                        messages.len(),
                        level.label()
                    );
                }
                text.push('\n');
                text.push_str(&messages.join("\n"));
                Ok(Report::Text("Console", text))
            }
            Self::Requests {
                include_static,
                filter,
                all,
            } => {
                let state = tab.state.lock().expect("diagnostic state");
                let mut text = String::new();
                let mut hidden = 0;
                for request in state.requests.playwright_records(all) {
                    let successful = request.failure.is_none()
                        && request.status_code().is_some_and(|code| code < 400);
                    if !include_static
                        && !matches!(request.kind.as_str(), "fetch" | "xhr")
                        && successful
                    {
                        hidden += 1;
                        continue;
                    }
                    if filter
                        .as_ref()
                        .is_some_and(|filter| !filter.is_match(&request.url))
                    {
                        continue;
                    }
                    let _ = write!(
                        text,
                        "{}. [{}] {}",
                        request.id,
                        request.method,
                        printable_url(&request.url)
                    );
                    if let Some(status) = request.status_line() {
                        let _ = write!(text, " => {status}");
                    }
                    text.push('\n');
                }
                if hidden > 0 {
                    let (plural, pronoun) = if hidden == 1 {
                        ("", "it")
                    } else {
                        ("s", "them")
                    };
                    let _ = write!(
                        text,
                        "\nNote: {hidden} static request{plural} not shown, run with \"static\" option to see {pronoun}."
                    );
                }
                Ok(Report::Text("Network", text.trim_end().to_owned()))
            }
            Self::Request { index, part } => {
                let record = || {
                    tab.state
                        .lock()
                        .expect("diagnostic state")
                        .requests
                        .playwright_record(index)
                        .cloned()
                };
                let mut request = record().ok_or_else(|| ToolError::invalid(format!("Request #{index} not found. Use browser_network_requests to see available indexes.")))?;
                match part {
                    None => Ok(Report::Text("Request", request_details(&request))),
                    Some(Part::RequestHeaders) => Ok(Report::Text(
                        "Request headers",
                        headers(&request.headers, ""),
                    )),
                    Some(Part::ResponseHeaders) if request.status_code().is_some() => Ok(
                        Report::Text("Response headers", headers(&request.response_headers, "")),
                    ),
                    Some(Part::RequestBody) if request.has_body => Ok(request_payload(
                        connection, &request,
                    )
                    .await
                    .map_or(Report::Empty, |raw| {
                        Report::Text("Request body", String::from_utf8_lossy(&raw).into_owned())
                    })),
                    Some(Part::ResponseBody) if can_read_response(&request) => {
                        if !request.finished {
                            let _ = timeout(Duration::from_secs(5), async {
                                while record().is_some_and(|current| !current.finished) {
                                    connection.receive().await?;
                                }
                                Ok::<_, ToolError>(())
                            })
                            .await;
                            if let Some(current) = record() {
                                request = current;
                            }
                        }
                        let Some(body) = response_payload(connection, &request).await else {
                            return Ok(Report::Empty);
                        };
                        let mime = media_type(&request);
                        if text_mime(mime) {
                            Ok(Report::Text(
                                "Response body",
                                String::from_utf8_lossy(&body).into_owned(),
                            ))
                        } else if body.is_empty() {
                            Ok(Report::Empty)
                        } else {
                            let extension = match mime {
                                "image/png" => "png",
                                "image/jpeg" => "jpg",
                                "image/webp" => "webp",
                                "application/pdf" => "pdf",
                                _ => "bin",
                            };
                            Ok(Report::Binary(body, extension))
                        }
                    }
                    _ => Ok(Report::Empty),
                }
            }
        }
    }
}

fn headers(map: &serde_json::Map<String, serde_json::Value>, indent: &str) -> String {
    map.iter()
        .map(|(name, value)| {
            let value = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            format!("{indent}{name}: {value}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn printable_url(url: &str) -> &str {
    if url.starts_with("data:") && url.len() > 160 {
        url.split_once(',').map_or(url, |(prefix, _)| prefix)
    } else {
        url
    }
}

fn media_type(request: &Request) -> &str {
    request
        .response_headers
        .get("content-type")
        .and_then(|header| header.as_str())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
}

fn text_mime(mime: &str) -> bool {
    mime.starts_with("text/")
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
        || matches!(
            mime,
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-www-form-urlencoded"
        )
}

fn can_read_response(request: &Request) -> bool {
    request
        .status_code()
        .is_some_and(|status| status >= 200 && !matches!(status, 204 | 304))
}

fn request_details(request: &Request) -> String {
    let mut text = format!(
        "#{} [{}] {}\n\n  General\n",
        request.id,
        request.method,
        printable_url(&request.url)
    );
    if let Some(status) = request.status_line() {
        let _ = writeln!(text, "    status:    {status}");
    }
    if let Some(duration) = request.duration_ms {
        let _ = writeln!(text, "    duration:  {duration}ms");
    }
    let _ = writeln!(text, "    type:      {}", request.kind);
    let mime = media_type(request);
    if !mime.is_empty() {
        let _ = writeln!(text, "    mimeType:  {mime}");
    }
    for (title, map) in [
        ("Request headers", &request.headers),
        ("Response headers", &request.response_headers),
    ] {
        if !map.is_empty() {
            let _ = writeln!(text, "\n  {title}\n{}", headers(map, "    "));
        }
    }
    for (part, present) in [
        ("request", request.has_body),
        ("response", can_read_response(request)),
    ] {
        if present {
            let _ = writeln!(
                text,
                "\nCall browser_network_request with part=\"{part}-body\" to read the {part} body."
            );
        }
    }
    text.trim_end().to_owned()
}
