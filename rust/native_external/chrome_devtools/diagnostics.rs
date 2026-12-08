mod console;
mod network;
pub(in crate::native_external) mod playwright;

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use rmcp::model::{CallToolResult, ContentBlock};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    chrome::Connection,
    tools::{ToolError, ToolResult},
};

use super::{browser_error, required};

const RETAINED_NAVIGATIONS: usize = 3;
const MAX_RECORDS_PER_NAVIGATION: usize = 10_000;
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

pub(super) enum Action {
    ListConsole(console::List),
    GetConsole(console::Get),
    ListNetwork(network::List),
    GetNetwork(network::Get),
}

impl Action {
    pub(super) fn page_id(&self) -> f64 {
        match self {
            Self::ListConsole(args) => args.page_id,
            Self::GetConsole(args) => args.page_id,
            Self::ListNetwork(args) => args.page_id,
            Self::GetNetwork(args) => args.page_id,
        }
    }

    pub(super) fn blocked_by_dialog(&self) -> bool {
        matches!(self, Self::GetNetwork(_))
    }

    pub(super) async fn run(
        self,
        connection: &mut Connection,
        tab: &Tab,
    ) -> ToolResult<CallToolResult> {
        match self {
            Self::ListConsole(args) => {
                let state = tab.state.lock().expect("diagnostic state");
                args.list(&state.console)
            }
            Self::GetConsole(args) => {
                let record = tab
                    .state
                    .lock()
                    .expect("diagnostic state")
                    .console
                    .find(|record| record.id as f64 == args.msgid)
                    .cloned()
                    .ok_or_else(|| browser_error("Request not found for selected page"))?;
                record.detail(connection).await
            }
            Self::ListNetwork(args) => {
                let state = tab.state.lock().expect("diagnostic state");
                args.list(&state.requests)
            }
            Self::GetNetwork(args) => args.get(connection, tab).await,
        }
    }
}

pub(super) struct Tab {
    session: String,
    state: Arc<Mutex<Capture>>,
}

impl Tab {
    pub(super) fn has_file_chooser(&self) -> bool {
        self.state
            .lock()
            .expect("diagnostic state")
            .chooser
            .is_some()
    }

    pub(super) async fn upload(
        &self,
        connection: &mut Connection,
        files: Option<&[super::output::OpenInput]>,
    ) -> ToolResult<()> {
        let chooser = self
            .state
            .lock()
            .expect("diagnostic state")
            .chooser
            .ok_or_else(|| browser_error("No file chooser visible"))?;
        if let Some(files) = files {
            if files.len() > 1 && !chooser.multiple {
                return Err(ToolError::invalid(
                    "Multiple files require a file chooser with the multiple attribute",
                ));
            }
            connection
                .send(
                    "DOM.setFileInputFiles",
                    json!({
                        "backendNodeId":chooser.backend,
                        "files":files.iter().map(|file| &file.path).collect::<Vec<_>>()
                    }),
                    Some(&self.session),
                )
                .await?;
        }
        let mut state = self.state.lock().expect("diagnostic state");
        if state.chooser == Some(chooser) {
            state.chooser = None;
        }
        Ok(())
    }
    pub(super) fn is_attached(&self, connection: &Connection) -> bool {
        connection.is_listening(&self.session)
    }

    pub(super) async fn attach(
        connection: &mut Connection,
        target: &str,
        playwright: bool,
    ) -> ToolResult<Self> {
        let session = connection.attach(target).await?;
        let initialized = async {
            connection
                .send("Page.enable", json!({}), Some(&session))
                .await?;
            let tree = connection
                .send("Page.getFrameTree", json!({}), Some(&session))
                .await?;
            let root = &tree["frameTree"]["frame"];
            let loader = required(root, "loaderId")?;
            let frame = required(root, "id")?;
            let state = Arc::new(Mutex::new(Capture {
                session: session.clone(),
                console: History::new(loader, playwright),
                requests: network::Requests::new(frame, loader, playwright),
                playwright,
                chooser: None,
            }));
            let events = state.clone();
            connection
                .listen_for_diagnostics(&session, move |message| {
                    events.lock().expect("diagnostic state").observe(message);
                })
                .await?;
            connection
                .send("Runtime.enable", json!({}), Some(&session))
                .await?;
            if playwright {
                connection
                    .send("Log.enable", json!({}), Some(&session))
                    .await?;
                connection
                    .send(
                        "Page.setInterceptFileChooserDialog",
                        json!({"enabled":true}),
                        Some(&session),
                    )
                    .await?;
            }
            connection
                .send(
                    "Network.enable",
                    json!({"maxPostDataSize": 65536}),
                    Some(&session),
                )
                .await?;
            Ok::<_, ToolError>(state)
        }
        .await;
        match initialized {
            Ok(state) => Ok(Self { session, state }),
            Err(error) => {
                let _ = connection.detach(&session).await;
                Err(error)
            }
        }
    }
}

struct Capture {
    session: String,
    console: History<console::Message>,
    requests: network::Requests,
    playwright: bool,
    chooser: Option<FileChooser>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileChooser {
    backend: i64,
    multiple: bool,
}

impl Capture {
    fn observe(&mut self, message: &Value) {
        let Some(session) = message["sessionId"].as_str() else {
            return;
        };
        let params = &message["params"];
        match message["method"].as_str() {
            Some("Page.frameNavigated")
                if session == self.session && params["frame"].get("parentId").is_none() =>
            {
                if let Some(loader) = params["frame"]["loaderId"].as_str() {
                    self.console.navigate(loader);
                    self.chooser = None;
                    if let Some(frame) = params["frame"]["id"].as_str() {
                        self.requests.committed(frame, loader);
                    }
                }
            }
            Some("Runtime.consoleAPICalled") => self
                .console
                .push(|id| console::Message::from_call(id, params).in_session(session)),
            Some("Runtime.exceptionThrown") => self.console.push(|id| {
                console::Message::from_exception(id, &params["exceptionDetails"])
                    .in_session(session)
            }),
            Some("Page.fileChooserOpened") if self.playwright && session == self.session => {
                self.chooser = params["backendNodeId"].as_i64().map(|backend| FileChooser {
                    backend,
                    multiple: params["mode"] == "selectMultiple",
                });
            }
            Some("Log.entryAdded") if self.playwright && params["entry"]["source"] != "worker" => {
                self.console
                    .push(|id| console::Message::from_log(id, &params["entry"]).in_session(session))
            }
            Some(method) if method.starts_with("Network.") => {
                self.requests.observe(session, method, params)
            }
            _ => {}
        }
    }
}

struct History<T> {
    next_id: u64,
    loader: String,
    documents: VecDeque<VecDeque<T>>,
    session_bounded: bool,
    total: usize,
}

impl<T> History<T> {
    fn new(loader: &str, session_bounded: bool) -> Self {
        Self {
            next_id: 1,
            loader: loader.into(),
            documents: VecDeque::from([VecDeque::new()]),
            session_bounded,
            total: 0,
        }
    }

    fn navigate(&mut self, loader: &str) {
        if !loader.is_empty() && self.loader != loader {
            loader.clone_into(&mut self.loader);
            self.documents.push_back(VecDeque::new());
            if self.session_bounded {
                self.discard_empty_documents();
            } else if self.documents.len() > RETAINED_NAVIGATIONS {
                self.documents.pop_front();
            }
        }
    }

    fn push(&mut self, create: impl FnOnce(u64) -> T) {
        if self.session_bounded && self.total >= MAX_RECORDS_PER_NAVIGATION {
            self.discard_empty_documents();
            self.documents
                .front_mut()
                .expect("current document")
                .pop_front();
            self.total -= 1;
        }
        let items = self.documents.back_mut().expect("current document");
        if items.len() >= MAX_RECORDS_PER_NAVIGATION {
            items.pop_front();
        }
        items.push_back(create(self.next_id));
        if self.session_bounded {
            self.total += 1;
        }
        self.next_id += 1;
    }

    fn discard_empty_documents(&mut self) {
        while self.documents.len() > 1 && self.documents.front().is_some_and(VecDeque::is_empty) {
            self.documents.pop_front();
        }
    }

    fn entries(&self, preserved: bool) -> impl Iterator<Item = &T> {
        let skip = if preserved {
            0
        } else {
            self.documents.len() - 1
        };
        self.documents.iter().skip(skip).flatten()
    }

    fn find(&self, filter: impl FnMut(&&T) -> bool) -> Option<&T> {
        self.entries(true).find(filter)
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pagination {
    page_size: Option<f64>,
    page_idx: Option<f64>,
}

impl Pagination {
    fn response(
        self,
        kind: &str,
        field: &str,
        empty: &str,
        entries: &[Value],
        render: impl Fn(&Value) -> String,
    ) -> ToolResult<CallToolResult> {
        let integer = |value: f64, min: f64| {
            value.fract() == 0.0 && (min..=MAX_SAFE_INTEGER).contains(&value)
        };
        if self.page_size.is_some_and(|size| !integer(size, 1.0))
            || self.page_idx.is_some_and(|idx| !integer(idx, 0.0))
        {
            return Err(ToolError::invalid(
                "pageSize must be positive and pageIdx must be nonnegative",
            ));
        }
        let mut lines = vec![format!("## {kind}")];
        if entries.is_empty() {
            lines.push(empty.into());
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                lines.join("\n"),
            )]));
        }
        let count = entries.len();
        let size = self.page_size.map_or(count, |size| size as usize);
        let pages = count.div_ceil(size);
        let requested = self.page_size.and(self.page_idx).unwrap_or_default() as usize;
        let invalid = requested >= pages;
        let page = if invalid { 0 } else { requested };
        let start = page * size;
        let end = (start + size).min(count);
        let previous = page > 0;
        let next = page + 1 < pages;
        if invalid {
            lines.push("Invalid page number provided. Showing first page.".into());
        }
        lines.push(format!(
            "Showing {}-{end} of {count} (Page {} of {pages}).",
            start + 1,
            page + 1
        ));
        if next {
            lines.push(format!("Next page: {}", page + 1));
        }
        if previous {
            lines.push(format!("Previous page: {}", page - 1));
        }
        let shown = &entries[start..end];
        lines.extend(shown.iter().map(render));
        Ok(response(
            json!({
                (field):shown,
                "pagination":{
                    "currentPage":page,"totalPages":pages,"hasNextPage":next,
                    "hasPreviousPage":previous,"startIndex":start,"endIndex":end,"invalidPage":invalid
                }
            }),
            lines.join("\n"),
        ))
    }
}

fn response(data: Value, text: String) -> CallToolResult {
    let mut result = CallToolResult::structured(data);
    result.content = vec![ContentBlock::text(text)];
    result
}
