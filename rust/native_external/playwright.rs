mod diagnostics;
#[cfg(test)]
mod host_code;
mod interaction;
mod snapshot;
pub(super) mod storage;
mod transfer;

use std::{
    collections::HashMap,
    env,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use process_wrap::tokio::ChildWrapper;
use rmcp::{
    ErrorData,
    model::{CallToolResult, ContentBlock, JsonObject},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::Mutex,
    time::{Instant, sleep, timeout},
};
use url::Url;

use crate::{
    chrome::{Browser, endpoint_for_profile},
    external::{self, PlaywrightProfile, PlaywrightViewport},
    files::{WorkspaceConfig, Workspaces},
    tools::{ToolError, ToolResult},
};

use super::chrome_devtools::{ChromeDevTools, PlaywrightEdit, output};

pub struct Playwright {
    executable: Option<PathBuf>,
    workspaces: Vec<WorkspaceConfig>,
    session: Mutex<Option<Session>>,
    profile: PlaywrightProfile,
}

struct Session {
    child: Box<dyn ChildWrapper>,
    _profile: TempDir,
    endpoint: String,
    output: PathBuf,
    workspaces: Workspaces,
    frontend: ChromeDevTools,
    refs: HashMap<u64, snapshot::References>,
    viewport: Option<PlaywrightViewport>,
    modal: Option<(u64, String)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Navigate {
    url: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Size {
    width: f64,
    height: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Tabs {
    action: TabAction,
    index: Option<f64>,
    url: Option<String>,
    isolated_context: Option<String>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum TabAction {
    List,
    New,
    Close,
    Select,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Wait {
    time: Option<f64>,
    text: Option<String>,
    text_gone: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Dialog {
    accept: bool,
    prompt_text: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Press {
    key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hover {
    #[serde(rename = "element")]
    _element: Option<String>,
    target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Type {
    #[serde(rename = "element")]
    _element: Option<String>,
    target: String,
    text: String,
    #[serde(default)]
    submit: bool,
    #[serde(default)]
    slowly: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Select {
    #[serde(rename = "element")]
    _element: Option<String>,
    target: String,
    values: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Screenshot {
    element: Option<String>,
    target: Option<String>,
    #[serde(rename = "type")]
    format: Option<ImageFormat>,
    filename: Option<PathBuf>,
    #[serde(default)]
    full_page: bool,
    #[serde(default, rename = "scale")]
    _scale: ImageScale,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ImageFormat {
    #[default]
    Png,
    Jpeg,
    Webp,
}

impl ImageFormat {
    fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
        }
    }

    fn file_hint(name: &Path) -> Option<Self> {
        match name.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "png" => Some(Self::Png),
            "jpeg" | "jpg" => Some(Self::Jpeg),
            "webp" => Some(Self::Webp),
            _ => None,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ImageScale {
    #[default]
    Css,
    Device,
}

enum Action {
    Close,
    Navigate(Navigate),
    Back,
    Resize(Size),
    Tabs(Tabs),
    Wait(Wait),
    Dialog(Dialog),
    Snapshot(snapshot::Args),
    Press(Press),
    Hover(Hover),
    Type(Type),
    Select(Select),
    Screenshot(Screenshot),
    Diagnostics(diagnostics::Action),
    Interaction(interaction::Action),
    Transfer(transfer::Action),
}

impl Playwright {
    pub(super) async fn hybrid_target(&self) -> ToolResult<super::BrowserTarget> {
        let mut slot = self.session.lock().await;
        let session = slot.as_mut().ok_or_else(|| {
            error("No open pages available. Navigate in Rust before calling the upstream tool")
        })?;
        if !matches!(session.child.try_wait(), Ok(None)) {
            return Err(error("The Rust-owned browser has already closed"));
        }
        let current = session.current().await?;
        session.refresh_dialog(current.id).await;
        if session
            .modal
            .as_ref()
            .is_some_and(|(id, _)| *id == current.id)
            || session
                .frontend
                .playwright_file_chooser_at(&session.endpoint, current.id)
                .await?
        {
            return Err(error(
                "Answer the open dialog or file chooser in Rust before calling the upstream tool",
            ));
        }
        session
            .frontend
            .hybrid_target(
                || Ok(session.endpoint.clone()),
                Some(current.id as f64),
                false,
            )
            .await
    }

    pub(super) async fn hybrid_browser_running(&self) -> bool {
        self.session
            .lock()
            .await
            .as_mut()
            .is_some_and(|session| matches!(session.child.try_wait(), Ok(None)))
    }

    pub fn new(
        executable: Option<PathBuf>,
        workspaces: Vec<WorkspaceConfig>,
        profile: PlaywrightProfile,
    ) -> Self {
        Self {
            executable,
            workspaces,
            session: Mutex::new(None),
            profile,
        }
    }

    pub async fn call(&self, name: &str, input: JsonObject) -> Result<CallToolResult, ErrorData> {
        let action = match name {
            "browser_close" => {
                let _: Empty = super::args(input)?;
                Action::Close
            }
            "browser_navigate" => Action::Navigate(super::args(input)?),
            "browser_navigate_back" => {
                let _: Empty = super::args(input)?;
                Action::Back
            }
            "browser_resize" => Action::Resize(super::args(input)?),
            "browser_tabs" => Action::Tabs(super::args(input)?),
            "browser_wait_for" => Action::Wait(super::args(input)?),
            "browser_handle_dialog" => Action::Dialog(super::args(input)?),
            "browser_snapshot" => Action::Snapshot(super::args(input)?),
            "browser_press_key" => Action::Press(super::args(input)?),
            "browser_hover" => Action::Hover(super::args(input)?),
            "browser_type" => Action::Type(super::args(input)?),
            "browser_select_option" => Action::Select(super::args(input)?),
            "browser_take_screenshot" => Action::Screenshot(super::args(input)?),
            "browser_console_messages" | "browser_network_request" | "browser_network_requests" => {
                Action::Diagnostics(diagnostics::Action::parse(name, input)?)
            }
            "browser_drop" | "browser_file_upload" => {
                Action::Transfer(transfer::Action::parse(name, input)?)
            }
            _ => Action::Interaction(interaction::Action::parse(name, input)?),
        };
        Ok(Box::pin(self.run(action))
            .await
            .unwrap_or_else(|error| super::failure(error.message())))
    }

    async fn run(&self, action: Action) -> ToolResult<CallToolResult> {
        let mut slot = self.session.lock().await;
        if slot
            .as_mut()
            .is_some_and(|session| !matches!(session.child.try_wait(), Ok(None)))
        {
            *slot = None;
        }
        if matches!(action, Action::Close) {
            if let Some(session) = slot.take() {
                session.close().await;
            }
            return Ok(Response::result(NO_TABS)
                .code("await browser.close();")
                .finish());
        }
        if let Action::Navigate(args) = &action {
            normalize_url(&args.url)?;
        }
        if let Action::Tabs(args) = &action {
            if matches!(args.action, TabAction::New)
                && let Some(url) = &args.url
                && !url.is_empty()
            {
                normalize_url(url)?;
            }
            if matches!(args.action, TabAction::Select) && args.index.is_none() {
                return Err(error("Tab index is required"));
            }
        }
        let starts_browser = matches!(
            action,
            Action::Navigate(_)
                | Action::Tabs(Tabs {
                    action: TabAction::List | TabAction::New,
                    ..
                })
        );
        let opened = slot.is_none();
        if opened && starts_browser {
            *slot = Some(
                Session::launch(
                    self.executable.as_deref(),
                    self.workspaces.clone(),
                    &self.profile,
                )
                .await?,
            );
        }
        let session = slot
            .as_mut()
            .ok_or_else(|| error("No open pages available."))?;
        let response = session.run(action, opened).await?;
        Ok(response.finish())
    }
}

const NO_TABS: &str = "No open tabs. Navigate to a URL to create one.";

impl Session {
    async fn launch(
        executable: Option<&Path>,
        workspaces: Vec<WorkspaceConfig>,
        settings: &PlaywrightProfile,
    ) -> ToolResult<Self> {
        if let Some(viewport) = settings.viewport {
            dimension(viewport.width.into())?;
            dimension(viewport.height.into())?;
        }
        let workspaces = Workspaces::new(workspaces).map_err(|err| error(err.to_string()))?;
        if settings.storage_state.is_some() && settings.user_data_dir.is_some() {
            return Err(error(
                "Use storageState with a temporary Playwright profile",
            ));
        }
        let storage = settings
            .storage_state
            .as_deref()
            .map(|path| storage::State::read(&workspaces, path))
            .transpose()?;
        let fallback = || {
            ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
                .into_iter()
                .filter_map(env::var_os)
                .map(|path| PathBuf::from(path).join("Google/Chrome/Application/chrome.exe"))
                .find(|path| path.is_file())
        };
        let executable = settings
            .executable_path
            .clone()
            .or_else(|| executable.map(Path::to_owned))
            .or_else(fallback)
            .ok_or_else(|| error("Chrome is unavailable for the Rust Playwright provider"))?;
        let profile = tempfile::Builder::new()
            .prefix("agentbridge-playwright-")
            .tempdir()
            .map_err(ToolError::io)?;
        let profile_path = settings.user_data_dir.as_deref().unwrap_or(profile.path());
        if !profile_path.is_absolute() {
            return Err(error("Playwright userDataDir must be an absolute path"));
        }
        let mut profile_arg = std::ffi::OsString::from("--user-data-dir=");
        profile_arg.push(profile_path);
        let mut command = Command::new(executable);
        if settings.headless.unwrap_or(true) {
            command.arg("--headless=new");
        }
        #[cfg(test)]
        if settings.headless == Some(false) {
            command.arg("--start-minimized");
        }
        command
            .args([
                "--remote-debugging-port=0",
                "--remote-debugging-address=127.0.0.1",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-sync",
                "--force-device-scale-factor=1",
                "--window-size=1280,820",
                "about:blank",
            ])
            .arg(profile_arg)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if settings.user_data_dir.is_some() {
            command
                .arg("--enable-logging=stderr")
                .stderr(Stdio::piped());
        }
        let mut child = external::managed_command(command)
            .spawn()
            .map_err(ToolError::io)?;
        let output = profile.path().join("AgentBridge output");
        std::fs::create_dir(&output).map_err(ToolError::io)?;
        let endpoint = timeout(Duration::from_secs(15), async {
            if let Some(stderr) = child.stderr().take() {
                // Prove this process owns the endpoint before using a profile
                // that may already contain a DevToolsActivePort file.
                let mut logs = BufReader::new(stderr).lines();
                while let Some(line) = logs.next_line().await.map_err(ToolError::io)? {
                    if let Some(endpoint) = line.strip_prefix("DevTools listening on ") {
                        let endpoint = endpoint.to_owned();
                        tokio::spawn(async move {
                            let _ = tokio::io::copy(&mut logs.into_inner(), &mut tokio::io::sink())
                                .await;
                        });
                        loop {
                            if child.try_wait().map_err(ToolError::io)?.is_some() {
                                break;
                            }
                            if endpoint_for_profile(profile_path)
                                .is_ok_and(|active| active == endpoint)
                            {
                                return Ok(endpoint);
                            }
                            sleep(Duration::from_millis(40)).await;
                        }
                        break;
                    }
                }
                return Err(error(
                    "Chrome did not start with the requested Playwright userDataDir",
                ));
            }
            loop {
                if child.try_wait().map_err(ToolError::io)?.is_some() {
                    return Err(error(
                        "Chrome exited before the Playwright connection was ready",
                    ));
                }
                if let Ok(endpoint) = endpoint_for_profile(profile.path()) {
                    return Ok(endpoint);
                }
                sleep(Duration::from_millis(40)).await;
            }
        })
        .await
        .map_err(|_| error("Chrome did not open a local Playwright connection"))??;
        if let Some(storage) = &storage {
            Browser::default()
                .with_targets(
                    || Ok(endpoint.clone()),
                    async |connection, _| storage.apply(connection, None).await,
                )
                .await?;
        }
        let session = Self {
            child,
            _profile: profile,
            endpoint,
            output,
            workspaces,
            frontend: ChromeDevTools::playwright(storage),
            refs: HashMap::new(),
            viewport: settings.viewport,
            modal: None,
        };
        if session.viewport.is_some() {
            let page = session.current().await?;
            session.apply_profile_viewport(page.id).await?;
        }
        Ok(session)
    }

    async fn close(mut self) {
        let browser = Browser::default();
        let _ = timeout(
            Duration::from_secs(3),
            browser.with_targets(
                || Ok(self.endpoint.clone()),
                async |connection, _| connection.send("Browser.close", json!({}), None).await,
            ),
        )
        .await;
        let _ = timeout(Duration::from_secs(3), self.child.wait()).await;
    }

    async fn chrome(&self, tool: &str, arguments: Value) -> ToolResult<CallToolResult> {
        let arguments = arguments
            .as_object()
            .expect("Chrome arguments are an object")
            .clone();
        let result = self
            .frontend
            .call_at(tool, arguments, || Ok(self.endpoint.clone()))
            .await
            .map_err(|reason| error(reason.message.into_owned()))?;
        if result.is_error == Some(true) {
            return Err(error(
                result
                    .content
                    .iter()
                    .filter_map(|block| block.as_text())
                    .map(|text| text.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ));
        }
        Ok(result)
    }

    async fn pages(&self) -> ToolResult<Vec<Page>> {
        let listed = self.chrome("list_pages", json!({})).await?;
        pages(listed)
    }

    async fn current(&self) -> ToolResult<Page> {
        self.pages()
            .await?
            .into_iter()
            .find(|page| page.selected)
            .ok_or_else(|| error("No open pages available."))
    }

    async fn ensure_page(&self) -> ToolResult<Page> {
        if let Some(page) = self.pages().await?.into_iter().find(|page| page.selected) {
            return Ok(page);
        }
        self.new_page(None).await
    }

    async fn new_page(&self, context: Option<String>) -> ToolResult<Page> {
        let mut input = json!({"url":"about:blank"});
        if let Some(context) = context {
            input["isolatedContext"] = json!(context);
        }
        let page = pages(self.chrome("new_page", input).await?)?
            .into_iter()
            .find(|page| page.selected)
            .ok_or_else(|| error("Chrome did not create a tab"))?;
        self.apply_profile_viewport(page.id).await?;
        Ok(page)
    }

    async fn apply_profile_viewport(&self, page: u64) -> ToolResult<()> {
        if let Some(PlaywrightViewport { width, height }) = self.viewport {
            self.chrome(
                "emulate",
                json!({"pageId":page,"viewport":format!("{width}x{height}")}),
            )
            .await?;
        }
        Ok(())
    }

    async fn run(&mut self, action: Action, opened: bool) -> ToolResult<Response> {
        let reply = match action {
            Action::Close => unreachable!("close is handled before opening a browser"),
            Action::Tabs(args) => return self.tabs(args, opened).await,
            Action::Navigate(args) => {
                let url = normalize_url(&args.url)?;
                let page = self.ensure_page().await?;
                self.navigate(page.id, &url).await?;
                self.snapshot(
                    Response::default().code(format!("await page.goto({});", json!(url))),
                    snapshot::Args::default(),
                )
                .await?
            }
            Action::Back => {
                let page = self.current().await?;
                let result = self
                    .chrome("navigate_page", json!({"pageId":page.id,"type":"back"}))
                    .await;
                match result {
                    Ok(response) => self.observe_dialog(page.id, &response),
                    Err(reason) if reason.message().contains("No Chrome history entry") => {}
                    Err(reason) => return Err(reason),
                }
                self.snapshot(
                    Response::default().code("await page.goBack();"),
                    snapshot::Args::default(),
                )
                .await?
            }
            Action::Snapshot(args) => self.snapshot(Response::default(), args).await?,
            Action::Screenshot(args) => self.screenshot(args).await?,
            Action::Diagnostics(action) => Box::pin(action.run(self)).await?,
            Action::Interaction(action) => Box::pin(action.run(self)).await?,
            Action::Transfer(action) => Box::pin(action.run(self)).await?,
            Action::Press(args) => {
                let page = self.current().await?;
                let key = args
                    .key
                    .split('+')
                    .map(|part| {
                        if part == "ControlOrMeta" {
                            "Control"
                        } else {
                            part
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("+");
                self.chrome("press_key", json!({"pageId":page.id,"key":key}))
                    .await?;
                self.refresh_dialog(page.id).await;
                let response = Response::default()
                    .code(format!("await page.keyboard.press({});", json!(args.key)));
                if args.key == "Enter" || self.modal.is_some() {
                    self.snapshot(response, snapshot::Args::default()).await?
                } else {
                    response
                }
            }
            Action::Hover(args) => {
                let page = self.current().await?;
                let uid = self.target_uid(page.id, &args.target).await?;
                self.chrome("hover", json!({"pageId":page.id,"uid":uid}))
                    .await?;
                self.refresh_dialog(page.id).await;
                self.snapshot(
                    Response::default().code(format!(
                        "await page.locator({}).hover();",
                        json!(args.target)
                    )),
                    snapshot::Args::default(),
                )
                .await?
            }
            Action::Type(args) => {
                let page = self.current().await?;
                let uid = self.target_uid(page.id, &args.target).await?;
                let method = if args.slowly {
                    "pressSequentially"
                } else {
                    "fill"
                };
                let locator = format!("page.locator({})", json!(args.target));
                let mut code = format!("await {locator}.{method}({});", json!(args.text));
                if args.submit {
                    code.push_str(&format!("\nawait {locator}.press('Enter');"));
                }
                self.frontend
                    .playwright_edit_at(
                        &self.endpoint,
                        page.id,
                        uid,
                        PlaywrightEdit::Type {
                            text: args.text,
                            slowly: args.slowly,
                            submit: args.submit,
                        },
                    )
                    .await?;
                self.refresh_dialog(page.id).await;
                let response = Response::default().code(code);
                if args.submit || args.slowly || self.modal.is_some() {
                    self.snapshot(response, snapshot::Args::default()).await?
                } else {
                    response
                }
            }
            Action::Select(args) => {
                let page = self.current().await?;
                let uid = self.target_uid(page.id, &args.target).await?;
                let code = format!(
                    "await page.locator({}).selectOption({});",
                    json!(args.target),
                    json!(args.values)
                );
                self.frontend
                    .playwright_edit_at(
                        &self.endpoint,
                        page.id,
                        uid,
                        PlaywrightEdit::Select(args.values),
                    )
                    .await?;
                self.refresh_dialog(page.id).await;
                self.snapshot(Response::default().code(code), snapshot::Args::default())
                    .await?
            }
            Action::Resize(args) => {
                let page = self.current().await?;
                let width = dimension(args.width)?;
                let height = dimension(args.height)?;
                self.chrome(
                    "emulate",
                    json!({"pageId":page.id, "viewport":format!("{width}x{height}")}),
                )
                .await?;
                Response::default().code(format!(
                    "await page.setViewportSize({{ width: {width}, height: {height} }});"
                ))
            }
            Action::Wait(args) => {
                let page = self.current().await?;
                let response = self.wait(page.id, args).await?;
                self.snapshot(response, snapshot::Args::default()).await?
            }
            Action::Dialog(args) => {
                let page = self.current().await?;
                if !self.modal.as_ref().is_some_and(|(id, _)| *id == page.id) {
                    return Err(error("No dialog visible"));
                }
                let action = if args.accept { "accept" } else { "dismiss" };
                let mut arguments = json!({"pageId":page.id,"action":action});
                if let Some(prompt) = args.prompt_text {
                    arguments["promptText"] = json!(prompt);
                }
                self.chrome("handle_dialog", arguments).await?;
                self.modal = None;
                Response::default()
            }
        };
        Ok(reply)
    }

    async fn tabs(&mut self, args: Tabs, opened: bool) -> ToolResult<Response> {
        let mut response = Response::default();
        let mut snapshot = false;
        match args.action {
            TabAction::List => {
                self.ensure_page().await?;
            }
            TabAction::New => {
                let context = args
                    .isolated_context
                    .filter(|name| !name.is_empty() && name != "default");
                let url = args
                    .url
                    .as_deref()
                    .filter(|url| !url.is_empty())
                    .map(normalize_url)
                    .transpose()?;
                let old_blank = if opened && context.is_some() {
                    Some(self.current().await?.id)
                } else {
                    None
                };
                let page = if opened && context.is_none() {
                    self.current().await?
                } else {
                    self.new_page(context).await?
                };
                if let Some(old) = old_blank {
                    self.chrome("close_page", json!({"pageId":old})).await?;
                }
                if let Some(url) = url {
                    self.navigate(page.id, &url).await?;
                    response = response.code(format!("await page.goto({});", json!(url)));
                    snapshot = true;
                }
            }
            TabAction::Close | TabAction::Select => {
                let pages = self.pages().await?;
                let target = match args.index {
                    Some(n) if n >= 0.0 && n.fract() == 0.0 => pages.get(n as usize),
                    None => pages.iter().find(|page| page.selected),
                    _ => None,
                }
                .ok_or_else(|| {
                    error(format!(
                        "Tab {} not found",
                        args.index.map_or("undefined".into(), |n| n.to_string())
                    ))
                })?;
                if matches!(args.action, TabAction::Close) {
                    self.chrome("close_page", json!({"pageId":target.id}))
                        .await?;
                    self.refs.remove(&target.id);
                    if self.modal.as_ref().is_some_and(|(id, _)| *id == target.id) {
                        self.modal = None;
                    }
                } else {
                    self.chrome(
                        "select_page",
                        json!({"pageId":target.id,"bringToFront":true}),
                    )
                    .await?;
                }
            }
        }
        response.value = Some(render_tabs(&self.pages().await?));
        if snapshot {
            response = self.snapshot(response, snapshot::Args::default()).await?;
        }
        Ok(response)
    }

    async fn navigate(&mut self, id: u64, url: &str) -> ToolResult<()> {
        let reply = self
            .chrome("navigate_page", json!({"pageId":id,"type":"url","url":url}))
            .await?;
        self.observe_dialog(id, &reply);
        Ok(())
    }

    async fn screenshot(&self, args: Screenshot) -> ToolResult<Response> {
        if args.full_page && args.target.is_some() {
            return Err(error("fullPage cannot be used with element screenshots."));
        }
        let page = self.current().await?;
        let format = args
            .format
            .or_else(|| args.filename.as_deref().and_then(ImageFormat::file_hint))
            .unwrap_or_default();
        let extension = format.extension();
        let label = if args.target.is_some() {
            args.element.as_deref().unwrap_or("element")
        } else if args.full_page {
            "full page"
        } else {
            "viewport"
        };
        let automatic = args.filename.is_none();
        let filename = args.filename.unwrap_or_else(|| {
            let prefix = if args.target.is_some() {
                "element"
            } else {
                "page"
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            PathBuf::from(format!("{prefix}-{}.{extension}", now.as_millis()))
        });

        let scratch = tempfile::tempdir_in(&self.output).map_err(ToolError::io)?;
        let raw = scratch.path().join(format!("capture.{extension}"));
        let mut input =
            json!({"pageId":page.id,"format":extension,"fullPage":args.full_page,"filePath":raw});
        if matches!(format, ImageFormat::Jpeg) {
            input["quality"] = json!(90);
        }
        if let Some(target) = &args.target {
            input["uid"] = json!(self.target_uid(page.id, target).await?);
        }
        self.chrome("take_screenshot", input).await?;
        let image = std::fs::read(raw).map_err(ToolError::io)?;
        let path = if automatic {
            output::save_exact_in(&self.output, &self.output.join(&filename), &image)?
        } else {
            self.save_file(&filename, &image)?
        };
        let mut options = json!({"type":extension,"path":filename});
        if args.full_page {
            options["fullPage"] = json!(true);
        }
        let scope = args.target.map_or_else(
            || "page".to_owned(),
            |target| format!("page.locator({})", json!(target)),
        );
        let mut response =
            Response::result(format!("- [Screenshot of {label}]({})", path.display()))
                .code(format!("await {scope}.screenshot({options});"));
        if automatic && image.len() <= 2_000_000 {
            response.image = Some(ContentBlock::image(
                STANDARD.encode(image),
                format!("image/{extension}"),
            ));
        }
        Ok(response)
    }

    async fn target_uid(&self, id: u64, target: &str) -> ToolResult<String> {
        if snapshot::is_reference(target) {
            return self
                .refs
                .get(&id)
                .and_then(|refs| refs.resolve_ref(target))
                .map(str::to_owned)
                .ok_or_else(|| error("Use a current element reference from browser_snapshot"));
        }
        self.frontend
            .playwright_uid_at(&self.endpoint, id, target)
            .await
    }

    async fn refresh_dialog(&mut self, id: u64) {
        if let Some(kind) = self.frontend.playwright_pending_dialog(id).await {
            self.modal = Some((id, kind));
        }
    }

    fn observe_dialog(&mut self, id: u64, reply: &CallToolResult) {
        let kind = reply
            .content
            .iter()
            .filter_map(|content| content.as_text())
            .find_map(|text| {
                text.text.lines().find_map(|line| {
                    line.strip_prefix("Navigation paused at a ")
                        .and_then(|rest| rest.split_once(" dialog."))
                        .map(|(kind, _)| kind.to_owned())
                })
            });
        if let Some(kind) = kind {
            self.modal = Some((id, kind));
        }
    }

    async fn snapshot(
        &mut self,
        mut response: Response,
        mut args: snapshot::Args,
    ) -> ToolResult<Response> {
        let list = self.pages().await?;
        let page = list
            .iter()
            .find(|page| page.selected)
            .ok_or_else(|| error("No open pages available."))?;
        response.page = Some(page.markdown());
        if list.len() > 1 {
            response.tabs = Some(render_tabs(&list));
        }
        if let Some((id, kind)) = &self.modal
            && *id == page.id
        {
            response.modal = Some(format!(
                "- A {kind} dialog is open. Call browser_handle_dialog to answer it."
            ));
            return Ok(response);
        }
        if self
            .frontend
            .playwright_file_chooser_at(&self.endpoint, page.id)
            .await?
        {
            response.modal = Some("- [File chooser]: can be handled by browser_file_upload".into());
            return Ok(response);
        }
        let selector = args
            .target
            .as_deref()
            .filter(|target| !target.is_empty() && !snapshot::is_reference(target));
        let tree = self
            .frontend
            .playwright_snapshot_at(&self.endpoint, page.id, selector, args.boxes)
            .await?;
        let scoped = selector.is_some();
        if scoped {
            args.target = None;
        }
        let filename = args.filename.take();
        let yaml = self
            .refs
            .entry(page.id)
            .or_default()
            .render(&tree, args, scoped)?;
        response.snapshot = Some(match filename {
            Some(filename) => snapshot::Rendered::File(self.save_file(&filename, yaml.as_bytes())?),
            None => snapshot::Rendered::Inline(yaml),
        });
        Ok(response)
    }

    fn open_upload(&self, filename: &Path) -> ToolResult<output::OpenInput> {
        if (filename.is_relative() && self.workspaces.entries().is_empty())
            || filename.starts_with(&self.output)
        {
            let path = snapshot::output_path(&self.output, filename)?;
            output::open_input_in(&self.output, &path)
        } else {
            let path = self.workspaces.check(filename, false)?;
            output::open_input_in(&path.workspace.path, &path.path)
        }
    }

    fn save_file(&self, filename: &Path, bytes: &[u8]) -> ToolResult<PathBuf> {
        if (filename.is_relative() && self.workspaces.entries().is_empty())
            || filename.starts_with(&self.output)
        {
            let path = snapshot::output_path(&self.output, filename)?;
            output::save_exact_in(&self.output, &path, bytes)
        } else {
            let path = self.workspaces.check(filename, true)?;
            output::save_exact_in(&path.workspace.path, &path.path, bytes)
        }
    }

    fn file_result(
        &self,
        title: &str,
        data: String,
        filename: Option<&Path>,
    ) -> ToolResult<Response> {
        let text = match filename {
            Some(path) => format!(
                "- [{title}]({})",
                self.save_file(path, data.as_bytes())?.display()
            ),
            None => data,
        };
        Ok(Response::result(text))
    }

    async fn wait(&self, id: u64, args: Wait) -> ToolResult<Response> {
        let text = args.text.as_deref().filter(|value| !value.is_empty());
        let gone = args.text_gone.as_deref().filter(|value| !value.is_empty());
        if args
            .time
            .is_some_and(|time| !(0.0..=f64::MAX).contains(&time))
        {
            return Err(error("The wait time must be nonnegative"));
        }
        if text.is_none() && gone.is_none() {
            let requested = args
                .time
                .filter(|value| *value > 0.0)
                .ok_or_else(|| error("Either time, text or textGone must be provided"))?;
            let seconds = requested.min(30.0);
            sleep(Duration::from_secs_f64(seconds)).await;
            let note = if seconds != requested {
                format!("Waited for {seconds} seconds (requested {requested}, maximum is 30)")
            } else {
                format!("Waited for {seconds} seconds")
            };
            return Ok(Response::result(note).code(format!(
                "await new Promise(f => setTimeout(f, {seconds} * 1000));"
            )));
        }
        let seconds = args
            .time
            .filter(|value| *value > 0.0)
            .map_or(5.0, |value| value.min(30.0));
        let end = Instant::now() + Duration::from_secs_f64(seconds);
        let script = format!("() => ({TEXT_STATUS})({},{})", json!(text), json!(gone));
        let (value, state) = loop {
            let measured = timeout(
                end.saturating_duration_since(Instant::now()),
                self.evaluate(id, &script),
            )
            .await
            .map_err(|_| error("Timed out waiting for the requested text"))??;
            if measured[0] == true
                && let Some(text) = text
            {
                break (text, "visible");
            }
            if measured[1] == true
                && let Some(gone) = gone
            {
                break (gone, "hidden");
            }
            if Instant::now() >= end {
                return Err(error("Timed out waiting for the requested text"));
            }
            sleep(Duration::from_millis(40)).await;
        };
        Ok(
            Response::result(format!("Waited for {value}")).code(format!(
                "await page.getByText({}).first().waitFor({{ state: '{state}' }});",
                json!(value)
            )),
        )
    }

    async fn evaluate(&self, id: u64, function: &str) -> ToolResult<Value> {
        let result = self
            .chrome(
                "evaluate_script",
                json!({
                    "pageId":id, "function":function, "waitForStableDom":false
                }),
            )
            .await?;
        let serialized = result
            .content
            .iter()
            .filter_map(|block| block.as_text())
            .find_map(|text| {
                let (_, block) = text.text.split_once("```json\n")?;
                block.split_once("\n```").map(|(json, _)| json)
            })
            .ok_or_else(|| error("Chrome returned no script result"))?;
        serde_json::from_str(serialized).map_err(|_| error("Chrome returned invalid script data"))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    id: u64,
    title: String,
    url: String,
    selected: bool,
    isolated_context: Option<String>,
}

impl Page {
    fn markdown(&self) -> String {
        let mut lines = vec![format!("- Page URL: {}", self.url)];
        if !self.title.is_empty() {
            lines.push(format!("- Page Title: {}", self.title));
        }
        if let Some(context) = &self.isolated_context {
            lines.push(format!("- Isolated context: {context}"));
        }
        lines.join("\n")
    }
}

fn pages(reply: CallToolResult) -> ToolResult<Vec<Page>> {
    let data = reply
        .structured_content
        .ok_or_else(|| error("Chrome returned no tab list"))?;
    serde_json::from_value(data["pages"].clone())
        .map_err(|_| error("Chrome returned an invalid tab list"))
}

fn render_tabs(pages: &[Page]) -> String {
    if pages.is_empty() {
        return NO_TABS.into();
    }
    pages
        .iter()
        .enumerate()
        .map(|(index, page)| {
            let selected = if page.selected { " (current)" } else { "" };
            let context = page
                .isolated_context
                .as_ref()
                .map_or(String::new(), |name| format!(" [isolatedContext: {name}]"));
            format!(
                "- {index}:{selected} [{}]({}){context}",
                page.title, page.url
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Default)]
struct Response {
    value: Option<String>,
    code: Option<String>,
    tabs: Option<String>,
    page: Option<String>,
    modal: Option<String>,
    snapshot: Option<snapshot::Rendered>,
    image: Option<ContentBlock>,
}

impl Response {
    fn result(value: impl Into<String>) -> Self {
        Self {
            value: Some(value.into()),
            ..Self::default()
        }
    }
    fn code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    fn finish(self) -> CallToolResult {
        let mut sections = Vec::new();
        for (name, value) in [
            ("Result", self.value),
            (
                "Ran Playwright code",
                self.code.map(|code| format!("```js\n{code}\n```")),
            ),
            ("Open tabs", self.tabs),
            ("Page", self.page),
            ("Modal state", self.modal),
            ("Snapshot", self.snapshot.map(snapshot::Rendered::markdown)),
        ] {
            if let Some(value) = value {
                sections.push(format!("### {name}\n{value}"));
            }
        }
        let mut content = vec![ContentBlock::text(sections.join("\n"))];
        if let Some(image) = self.image {
            content.push(image);
        }
        CallToolResult::success(content)
    }
}

fn normalize_url(url: &str) -> ToolResult<String> {
    let url = url.trim();
    if url.is_empty() {
        return Err(error("Provide a URL"));
    }
    let had_scheme = url.contains("://")
        || ["about:", "data:", "blob:", "javascript:"]
            .iter()
            .any(|scheme| {
                url.get(..scheme.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
            });
    let absolute = if had_scheme {
        url.to_owned()
    } else if ["localhost", "127.0.0.1", "0.0.0.0", "[::1]"]
        .iter()
        .any(|host| url.starts_with(host))
    {
        format!("http://{url}")
    } else {
        format!("https://{url}")
    };
    let parsed = Url::parse(&absolute).map_err(|_| error("Provide a valid URL"))?;
    if parsed.scheme() == "file" {
        return Err(error(format!(
            "Access to \"file:\" protocol is blocked. Attempted URL: \"{absolute}\""
        )));
    }
    Ok(absolute)
}

fn dimension(value: f64) -> ToolResult<u32> {
    if value.fract() == 0.0 && (1.0..=10_000_000.0).contains(&value) {
        Ok(value as u32)
    } else {
        Err(error("Viewport width and height must be positive integers"))
    }
}

fn error(message: impl Into<String>) -> ToolError {
    ToolError::new("PLAYWRIGHT_ERROR", message)
}

const TEXT_STATUS: &str = r#"function(appears, disappears) {
    const normalize = text => text.replace(/[\s\u200b\u00ad]+/g, ' ').trim().toLowerCase();
    const visible = element => {
        if (!element) return false;
        const style = getComputedStyle(element);
        const rect = element.getBoundingClientRect();
        return style.visibility === 'visible' && rect.width > 0 && rect.height > 0;
    };
    const elements = document.body?.querySelectorAll('*') || [];
    const find = value => {
        const target = normalize(value);
        const text = element => normalize(element.textContent || '');
        for (const element of elements) {
            if (element.closest('script,style,noscript,template')) continue;
            if (text(element).includes(target) &&
                !Array.from(element.children).some(child => text(child).includes(target))) return element;
        }
        return null;
    };
    return [appears !== null && visible(find(appears)), disappears !== null && !visible(find(disappears))];
}"#;

#[cfg(test)]
mod tests;
