use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::timeout;
use url::Url;

use crate::{
    chrome::Connection,
    tools::{ToolError, ToolResult},
};

use super::browser_error;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct NewPageArgs {
    pub url: String,
    #[serde(default)]
    pub background: bool,
    pub isolated_context: Option<String>,
    pub timeout: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct NavigateArgs {
    #[serde(rename = "type", default)]
    kind: Kind,
    url: Option<String>,
    #[serde(default)]
    ignore_cache: bool,
    #[serde(default)]
    handle_before_unload: DialogAction,
    init_script: Option<String>,
    pub timeout: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct DialogArgs {
    pub page_id: f64,
    action: DialogAction,
    prompt_text: Option<String>,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    #[default]
    Url,
    Back,
    Forward,
    Reload,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum DialogAction {
    #[default]
    Accept,
    Dismiss,
}

pub(super) enum Completion {
    Loaded,
    BeforeUnloadAccepted,
    BeforeUnloadDismissed,
    Blocked(PendingDialog),
}

pub(super) struct PendingDialog {
    session: String,
    script: Option<String>,
    input_cleanup: Vec<(&'static str, Value)>,
    pub kind: String,
}

impl NavigateArgs {
    pub(super) fn reload() -> Self {
        let mut args = Self::for_new_page(String::new(), None);
        args.kind = Kind::Reload;
        args.url = None;
        args
    }

    pub fn for_new_page(url: String, timeout: Option<i64>) -> Self {
        Self {
            kind: Kind::Url,
            url: Some(url),
            ignore_cache: false,
            handle_before_unload: DialogAction::Accept,
            init_script: None,
            timeout,
        }
    }

    pub fn validate(&self) -> ToolResult<()> {
        if matches!(self.kind, Kind::Url) && self.url.is_none() {
            return Err(ToolError::invalid("Provide a URL or a navigation type"));
        }
        if let Some(url) = &self.url {
            validate_url(url)?;
        }
        Ok(())
    }

    async fn command(
        &self,
        connection: &mut Connection,
        session: &str,
    ) -> ToolResult<(&'static str, Value)> {
        match self.kind {
            Kind::Url => Ok(("Page.navigate", json!({"url":self.url}))),
            Kind::Reload => Ok(("Page.reload", json!({"ignoreCache":self.ignore_cache}))),
            Kind::Back | Kind::Forward => {
                let history = connection
                    .send("Page.getNavigationHistory", json!({}), Some(session))
                    .await?;
                let index = history["currentIndex"].as_i64().ok_or_else(|| {
                    browser_error("Chrome did not return the current history entry")
                })?;
                let offset = if matches!(self.kind, Kind::Back) {
                    -1
                } else {
                    1
                };
                let entry = usize::try_from(index + offset)
                    .ok()
                    .and_then(|index| history["entries"].get(index))
                    .and_then(|entry| entry["id"].as_i64())
                    .ok_or_else(|| browser_error("No Chrome history entry in that direction"))?;
                Ok(("Page.navigateToHistoryEntry", json!({"entryId":entry})))
            }
        }
    }
}

pub(super) fn wait_time(milliseconds: Option<i64>) -> Duration {
    match milliseconds.unwrap_or_default() {
        value if value > 0 => Duration::from_millis(value.min(105_000) as u64),
        _ => Duration::from_secs(30),
    }
}

fn validate_url(url: &str) -> ToolResult<()> {
    let mut inner = url.trim();
    for _ in 0..8 {
        if !inner
            .get(..12)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("view-source:"))
        {
            break;
        }
        inner = &inner[12..];
    }
    let parsed =
        Url::parse(inner).map_err(|_| ToolError::invalid("Provide an absolute Chrome URL"))?;
    let allowed = match parsed.scheme() {
        "http" | "https" | "file" | "data" | "blob" => true,
        "about" => matches!(parsed.path(), "blank" | "srcdoc"),
        "chrome" => matches!(
            parsed.host_str(),
            Some("newtab" | "new-tab-page" | "inspect")
        ),
        _ => false,
    };
    if !allowed {
        return Err(ToolError::invalid(
            "Chrome navigation does not allow this URL scheme",
        ));
    }
    Ok(())
}

pub(super) async fn navigate(
    connection: &mut Connection,
    target_id: &str,
    args: &NavigateArgs,
) -> ToolResult<Completion> {
    let session = connection.attach(target_id).await?;
    let mut script = None;
    let result = timeout(wait_time(args.timeout), async {
        connection
            .send("Page.enable", json!({}), Some(&session))
            .await?;
        connection
            .send(
                "Page.setLifecycleEventsEnabled",
                json!({"enabled":true}),
                Some(&session),
            )
            .await?;
        let tree = connection
            .send("Page.getFrameTree", json!({}), Some(&session))
            .await?;
        let frame = &tree["frameTree"]["frame"];
        let frame_id = frame["id"]
            .as_str()
            .ok_or_else(|| browser_error("Chrome did not return the main frame"))?;
        let original_loader = frame["loaderId"].as_str().unwrap_or_default();
        let (method, params) = args.command(connection, &session).await?;
        if let Some(source) = args
            .init_script
            .as_deref()
            .filter(|source| !source.is_empty())
        {
            let added = connection
                .send(
                    "Page.addScriptToEvaluateOnNewDocument",
                    json!({"source":source}),
                    Some(&session),
                )
                .await?;
            script = Some(
                added["identifier"]
                    .as_str()
                    .ok_or_else(|| {
                        browser_error("Chrome did not register the initialization script")
                    })?
                    .to_owned(),
            );
        }
        let id = connection.request(method, params, Some(&session)).await?;
        wait_for_navigation(connection, &session, id, frame_id, original_loader, args).await
    })
    .await
    .unwrap_or_else(|_| {
        Err(ToolError::new(
            "COMMAND_TIMEOUT",
            "Chrome navigation timed out",
        ))
    });

    if let Ok(Progress::Dialog(kind)) = result {
        return Ok(Completion::Blocked(PendingDialog {
            session,
            script,
            input_cleanup: Vec::new(),
            kind,
        }));
    }
    let cleanup = finish(connection, &session, script.as_deref()).await;
    let progress = result?;
    cleanup?;
    match progress {
        Progress::Loaded => Ok(Completion::Loaded),
        Progress::BeforeUnloadAccepted => Ok(Completion::BeforeUnloadAccepted),
        Progress::BeforeUnloadDismissed => Ok(Completion::BeforeUnloadDismissed),
        Progress::Dialog(_) => unreachable!("dialog sessions are retained above"),
    }
}

enum Progress {
    Loaded,
    BeforeUnloadAccepted,
    BeforeUnloadDismissed,
    Dialog(String),
}

async fn wait_for_navigation(
    connection: &mut Connection,
    session: &str,
    request: u64,
    frame: &str,
    original_loader: &str,
    args: &NavigateArgs,
) -> ToolResult<Progress> {
    let mut response = None;
    let mut dialog_request = None;
    let mut accepted = false;
    let mut loaded = None;
    let mut same_document = false;
    loop {
        let message = connection.receive().await?;
        let id = message["id"].as_u64();
        if id == Some(request) {
            response = Some(Connection::response(message));
        } else if dialog_request.is_some() && id == dialog_request {
            Connection::response(message)?;
            dialog_request = None;
            if args.handle_before_unload == DialogAction::Dismiss {
                return Ok(Progress::BeforeUnloadDismissed);
            }
            accepted = true;
        } else if message["sessionId"] == session {
            let data = &message["params"];
            match message["method"].as_str() {
                Some("Page.javascriptDialogOpening") if data["type"] == "beforeunload" => {
                    dialog_request = Some(
                        connection
                            .request(
                                "Page.handleJavaScriptDialog",
                                json!({"accept":args.handle_before_unload == DialogAction::Accept}),
                                Some(session),
                            )
                            .await?,
                    );
                }
                Some("Page.javascriptDialogOpening") => {
                    return Ok(Progress::Dialog(
                        data["type"].as_str().unwrap_or("JavaScript").to_owned(),
                    ));
                }
                Some("Page.lifecycleEvent")
                    if data["frameId"] == frame && data["name"] == "load" =>
                {
                    loaded = data["loaderId"].as_str().map(ToOwned::to_owned);
                }
                Some("Page.navigatedWithinDocument") if data["frameId"] == frame => {
                    same_document = true;
                }
                Some("Page.frameNavigated")
                    if data["frame"]["id"] == frame
                        && data["type"] == "BackForwardCacheRestore" =>
                {
                    loaded = data["frame"]["loaderId"].as_str().map(ToOwned::to_owned);
                }
                _ => {}
            }
        } else if message["method"] == "Target.detachedFromTarget"
            && message["params"]["sessionId"] == session
        {
            return Err(browser_error("The tab closed during navigation"));
        }

        let Some(response) = &response else { continue };
        if dialog_request.is_some() {
            continue;
        }
        let value = response
            .as_ref()
            .map_err(|error| ToolError::new(error.code(), error.message()))?;
        if let Some(error) = value["errorText"]
            .as_str()
            .filter(|error| !error.is_empty())
        {
            return Err(browser_error(error));
        }
        if value["isDownload"] == true {
            return Err(browser_error(
                "The URL started a download instead of loading a page",
            ));
        }
        let finished = if matches!(args.kind, Kind::Url) {
            value["loaderId"]
                .as_str()
                .is_none_or(|loader| loaded.as_deref() == Some(loader))
        } else {
            same_document
                || loaded
                    .as_deref()
                    .is_some_and(|loader| loader != original_loader)
        };
        if finished {
            return Ok(if accepted {
                Progress::BeforeUnloadAccepted
            } else {
                Progress::Loaded
            });
        }
    }
}

async fn finish(
    connection: &mut Connection,
    session: &str,
    script: Option<&str>,
) -> ToolResult<()> {
    if let Some(identifier) = script {
        let _ = timeout(
            Duration::from_secs(2),
            connection.send(
                "Page.removeScriptToEvaluateOnNewDocument",
                json!({"identifier":identifier}),
                Some(session),
            ),
        )
        .await;
    }
    connection.detach(session).await
}

impl PendingDialog {
    pub(super) fn opened_by_input(
        session: String,
        kind: String,
        input_cleanup: Vec<(&'static str, Value)>,
    ) -> Self {
        Self {
            session,
            kind,
            script: None,
            input_cleanup,
        }
    }

    pub(super) async fn handle(
        self,
        connection: &mut Connection,
        args: DialogArgs,
    ) -> ToolResult<()> {
        let mut params = json!({"accept":args.action == DialogAction::Accept});
        if let Some(text) = args.prompt_text {
            params["promptText"] = json!(text);
        }
        let result = timeout(
            Duration::from_secs(5),
            connection.send("Page.handleJavaScriptDialog", params, Some(&self.session)),
        )
        .await
        .unwrap_or_else(|_| {
            Err(ToolError::new(
                "COMMAND_TIMEOUT",
                "Chrome did not handle the dialog",
            ))
        });
        if result.is_ok() {
            for (method, params) in self.input_cleanup {
                let _ = timeout(
                    Duration::from_secs(2),
                    connection.send(method, params, Some(&self.session)),
                )
                .await;
            }
        }
        let cleanup = finish(connection, &self.session, self.script.as_deref()).await;
        result?;
        cleanup
    }
}
