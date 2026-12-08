mod diagnostics;
mod emulation;
mod evaluate;
mod heap;
mod input;
#[cfg(test)]
mod lighthouse;
mod navigation;
pub(super) mod output;
mod page;
mod performance;
mod playwright_snapshot;
mod screenshot;
mod snapshot;

use std::{collections::HashMap, time::Duration};

use rmcp::{
    ErrorData,
    model::{CallToolResult, ContentBlock, JsonObject},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    sync::Mutex,
    time::{sleep, timeout},
};

use crate::{
    chrome::{Browser, Connection, profile_endpoint},
    tools::{ToolError, ToolResult},
};
pub(super) use diagnostics::playwright as playwright_log_params;
pub(super) use diagnostics::playwright::{Query as PlaywrightQuery, Report as PlaywrightReport};
pub(super) use input::{MouseButton, PlaywrightEdit};
use navigation::{Completion, DialogArgs, NavigateArgs, NewPageArgs, PendingDialog};
use snapshot::{SnapshotArgs, Snapshots, WaitArgs};

#[derive(Default)]
pub struct ChromeDevTools {
    browser: Browser,
    tabs: Mutex<Tabs>,
}

#[derive(Default)]
struct Tabs {
    endpoint: String,
    generation: u64,
    ids: HashMap<String, u64>,
    next_id: u64,
    selected: Option<u64>,
    contexts: HashMap<String, String>,
    dialogs: HashMap<String, PendingDialog>,
    snapshots: Snapshots,
    emulation: HashMap<String, emulation::State>,
    diagnostics: HashMap<String, diagnostics::Tab>,
    playwright: bool,
    playwright_storage: Option<super::playwright::storage::State>,
    performance: performance::State,
}

struct Page {
    id: u64,
    target_id: String,
    title: String,
    url: String,
    isolated_context: Option<String>,
}

enum Action {
    List,
    Select(SelectArgs),
    Close(PageArgs),
    Resize(ResizeArgs),
    New(NewPageArgs),
    Navigate(f64, NavigateArgs),
    HandleDialog(DialogArgs),
    Snapshot(SnapshotArgs),
    HeapSnapshot(heap::Args),
    Evaluate(evaluate::Args),
    Emulate(emulation::Args),
    Diagnostics(diagnostics::Action),
    TraceStart(performance::Start),
    TraceStop(performance::Stop),
    TraceInsight(performance::Analyze),
    Screenshot(screenshot::Args),
    WaitFor(WaitArgs),
    Input(input::Action),
}

impl Action {
    fn budget(&self) -> Duration {
        match self {
            Self::New(args) => navigation::wait_time(args.timeout) + Duration::from_secs(10),
            Self::Navigate(_, args) => {
                navigation::wait_time(args.timeout) + Duration::from_secs(10)
            }
            Self::WaitFor(args) => args.duration() + Duration::from_secs(14),
            Self::TraceStart(_) => Duration::from_secs(115),
            _ => Duration::from_secs(60),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PageArgs {
    page_id: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SelectArgs {
    page_id: f64,
    #[serde(default)]
    bring_to_front: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResizeArgs {
    page_id: f64,
    width: f64,
    height: f64,
}

impl ChromeDevTools {
    pub(super) fn new(root: &std::path::Path, allow_node_trace_processor: bool) -> Self {
        Self {
            browser: Browser::default(),
            tabs: Mutex::new(Tabs {
                performance: performance::State::new(root, allow_node_trace_processor),
                ..Tabs::default()
            }),
        }
    }

    pub(super) async fn hybrid_target(
        &self,
        endpoint: impl Fn() -> ToolResult<String>,
        page_id: Option<f64>,
        lighthouse: bool,
    ) -> ToolResult<super::BrowserTarget> {
        self.browser.with_targets(endpoint, async |connection, targets| {
            let mut tabs = self.tabs.lock().await;
            let pages = tabs.refresh(connection.endpoint(), targets);
            let id = page_id.or(tabs.selected.map(|id| id as f64))
                .ok_or_else(|| browser_error("No open pages available"))?;
            let page = find_page(&pages, id)?;
            tabs.require_unblocked(page)?;
            let playwright_context = if lighthouse {
                if tabs.performance.is_recording() || tabs.emulation.contains_key(&page.target_id) {
                    return Err(browser_error("Lighthouse requires a tab without AgentBridge emulation or an active performance trace"));
                }
                None
            } else {
                let info = connection.send("Target.getTargetInfo", json!({"targetId":page.target_id}), None).await?;
                let id = required(&info["targetInfo"], "browserContextId")?.to_owned();
                let contexts = connection.send("Target.getBrowserContexts", json!({}), None).await?;
                let contexts = contexts["browserContextIds"].as_array()
                    .ok_or_else(|| browser_error("Chrome returned no browser context inventory"))?;
                let isolated = contexts.iter().any(|context| *context == id);
                if isolated && !tabs.contexts.values().any(|owned| *owned == id) {
                    return Err(browser_error("Chrome page belongs to an isolated context AgentBridge did not create"));
                }
                if !isolated && page.isolated_context.is_some() {
                    return Err(browser_error("The selected Chrome context closed during verification"));
                }
                Some(super::PlaywrightContext { id, isolated, scoped: !contexts.is_empty() })
            };
            Ok(super::BrowserTarget {
                endpoint: connection.endpoint().to_owned(),
                target_id: page.target_id.clone(),
                playwright_context,
            })
        }).await
    }

    pub(super) fn playwright(storage: Option<super::playwright::storage::State>) -> Self {
        Self {
            tabs: Mutex::new(Tabs {
                playwright: true,
                playwright_storage: storage,
                ..Tabs::default()
            }),
            ..Self::default()
        }
    }

    pub(super) async fn playwright_diagnostics_at(
        &self,
        endpoint: &str,
        page_id: u64,
        query: PlaywrightQuery,
    ) -> ToolResult<PlaywrightReport> {
        self.browser
            .with_targets(
                || Ok(endpoint.to_owned()),
                async |connection, targets| {
                    let mut tabs = self.tabs.lock().await;
                    let pages = tabs.refresh(connection.endpoint(), targets);
                    let page = find_page(&pages, page_id as f64)?;
                    let tab = tabs.track_diagnostics(connection, &page.target_id).await?;
                    query.run(connection, tab).await
                },
            )
            .await
    }

    pub async fn call(&self, tool: &str, input: JsonObject) -> Result<CallToolResult, ErrorData> {
        self.call_at(tool, input, profile_endpoint).await
    }

    pub(super) async fn call_at(
        &self,
        tool: &str,
        mut input: JsonObject,
        resolve_endpoint: impl Fn() -> ToolResult<String>,
    ) -> Result<CallToolResult, ErrorData> {
        let action = match tool {
            "list_pages" => {
                let _: NoArgs = super::args(input)?;
                Action::List
            }
            "select_page" => Action::Select(super::args(input)?),
            "close_page" => Action::Close(super::args(input)?),
            "resize_page" => Action::Resize(super::args(input)?),
            "new_page" => Action::New(super::args(input)?),
            "navigate_page" => {
                let page_id = input
                    .remove("pageId")
                    .and_then(|value| value.as_f64())
                    .ok_or_else(|| ErrorData::invalid_params("Provide a numeric pageId", None))?;
                Action::Navigate(page_id, super::args(input)?)
            }
            "handle_dialog" => Action::HandleDialog(super::args(input)?),
            "take_snapshot" => Action::Snapshot(super::args(input)?),
            "take_heapsnapshot" => Action::HeapSnapshot(super::args(input)?),
            "evaluate_script" => Action::Evaluate(super::args(input)?),
            "emulate" => Action::Emulate(super::args(input)?),
            "list_console_messages" => {
                Action::Diagnostics(diagnostics::Action::ListConsole(super::args(input)?))
            }
            "get_console_message" => {
                Action::Diagnostics(diagnostics::Action::GetConsole(super::args(input)?))
            }
            "list_network_requests" => {
                Action::Diagnostics(diagnostics::Action::ListNetwork(super::args(input)?))
            }
            "get_network_request" => {
                Action::Diagnostics(diagnostics::Action::GetNetwork(super::args(input)?))
            }
            "performance_start_trace" => Action::TraceStart(super::args(input)?),
            "performance_stop_trace" => Action::TraceStop(super::args(input)?),
            "performance_analyze_insight" => Action::TraceInsight(super::args(input)?),
            "take_screenshot" => Action::Screenshot(super::args(input)?),
            "wait_for" => Action::WaitFor(super::args(input)?),
            "click" => Action::Input(input::Action::Click(super::args(input)?)),
            "drag" => Action::Input(input::Action::Drag(super::args(input)?)),
            "fill" => Action::Input(input::Action::Fill(super::args(input)?)),
            "fill_form" => Action::Input(input::Action::FillForm(super::args(input)?)),
            "hover" => Action::Input(input::Action::Hover(super::args(input)?)),
            "press_key" => Action::Input(input::Action::Press(super::args(input)?)),
            "type_text" => Action::Input(input::Action::Type(super::args(input)?)),
            "upload_file" => Action::Input(input::Action::Upload(super::args(input)?)),
            _ => return Err(super::unknown_tool()),
        };
        let result = self.execute_action(action, resolve_endpoint).await;
        Ok(result.unwrap_or_else(|error| super::failure(error.message())))
    }

    pub(super) async fn playwright_edit_at(
        &self,
        endpoint: &str,
        page_id: u64,
        uid: String,
        edit: PlaywrightEdit,
    ) -> ToolResult<CallToolResult> {
        let action = Action::Input(input::Action::PlaywrightEdit { page_id, uid, edit });
        self.execute_action(action, || Ok(endpoint.to_owned()))
            .await
    }

    pub(super) async fn playwright_evaluate_at(
        &self,
        endpoint: &str,
        page_id: u64,
        uid: Option<String>,
        expression: String,
    ) -> ToolResult<CallToolResult> {
        let action = Action::Input(input::Action::PlaywrightEvaluate {
            page_id,
            uid,
            expression,
        });
        self.execute_action(action, || Ok(endpoint.to_owned()))
            .await
    }

    pub(super) async fn playwright_file_chooser_at(
        &self,
        endpoint: &str,
        page_id: u64,
    ) -> ToolResult<bool> {
        self.browser
            .with_targets(
                || Ok(endpoint.to_owned()),
                async |connection, targets| {
                    let mut tabs = self.tabs.lock().await;
                    let pages = tabs.refresh(connection.endpoint(), targets);
                    let page = find_page(&pages, page_id as f64)?;
                    Ok(tabs
                        .track_diagnostics(connection, &page.target_id)
                        .await?
                        .has_file_chooser())
                },
            )
            .await
    }

    pub(super) async fn playwright_upload_at(
        &self,
        endpoint: &str,
        page_id: u64,
        files: Option<&[output::OpenInput]>,
    ) -> ToolResult<()> {
        self.browser
            .with_targets(
                || Ok(endpoint.to_owned()),
                async |connection, targets| {
                    let mut tabs = self.tabs.lock().await;
                    let pages = tabs.refresh(connection.endpoint(), targets);
                    let page = find_page(&pages, page_id as f64)?;
                    tabs.require_unblocked(page)?;
                    tabs.track_diagnostics(connection, &page.target_id)
                        .await?
                        .upload(connection, files)
                        .await
                },
            )
            .await
    }

    pub(super) async fn playwright_pending_dialog(&self, page_id: u64) -> Option<String> {
        let tabs = self.tabs.lock().await;
        let (target, _) = tabs.ids.iter().find(|(_, id)| **id == page_id)?;
        tabs.dialogs.get(target).map(|dialog| dialog.kind.clone())
    }

    async fn execute_action(
        &self,
        action: Action,
        resolve_endpoint: impl Fn() -> ToolResult<String>,
    ) -> ToolResult<CallToolResult> {
        self.browser
            .with_targets_for(
                resolve_endpoint,
                action.budget(),
                async |connection, targets| {
                    let mut tabs = self.tabs.lock().await;
                    tabs.execute(action, connection, targets).await
                },
            )
            .await
    }
}

impl Tabs {
    fn refresh(&mut self, endpoint: &str, targets: Vec<Value>) -> Vec<Page> {
        if self.endpoint != endpoint {
            endpoint.clone_into(&mut self.endpoint);
            self.ids.clear();
            self.selected = None;
        }
        let mut pages = Vec::new();
        let mut ids = HashMap::new();
        for target in targets {
            if target["type"] != "page" || target["subtype"] == "prerender" {
                continue;
            }
            let Some(target_id) = target["targetId"].as_str() else {
                continue;
            };
            if ids.contains_key(target_id) {
                continue;
            }
            let id = match self.ids.get(target_id) {
                Some(id) => *id,
                None => {
                    self.next_id += 1;
                    self.next_id
                }
            };
            ids.insert(target_id.to_owned(), id);
            pages.push(Page {
                id,
                target_id: target_id.to_owned(),
                title: title(&target["title"]),
                url: target["url"].as_str().unwrap_or_default().to_owned(),
                isolated_context: self.contexts.iter().find_map(|(name, id)| {
                    (target["browserContextId"] == id.as_str()).then(|| name.clone())
                }),
            });
        }
        let selected_index = self
            .selected
            .filter(|_| self.playwright)
            .map(|selected| self.ids.values().filter(|id| **id < selected).count());
        self.ids = ids;
        self.dialogs
            .retain(|target_id, _| self.ids.contains_key(target_id));
        self.snapshots
            .retain(|target_id| self.ids.contains_key(target_id));
        self.emulation
            .retain(|target_id, _| self.ids.contains_key(target_id));
        self.diagnostics
            .retain(|target_id, _| self.ids.contains_key(target_id));
        pages.sort_unstable_by_key(|page| page.id);
        if !pages.iter().any(|page| Some(page.id) == self.selected) {
            let index = selected_index
                .unwrap_or_default()
                .min(pages.len().saturating_sub(1));
            self.selected = pages.get(index).map(|page| page.id);
        }
        pages
    }

    async fn execute(
        &mut self,
        action: Action,
        connection: &mut Connection,
        targets: Vec<Value>,
    ) -> ToolResult<CallToolResult> {
        if self.generation != connection.generation() {
            self.generation = connection.generation();
            self.contexts.clear();
            self.dialogs.clear();
            self.emulation.clear();
            self.diagnostics.clear();
            self.performance.reset();
        }
        let mut pages = self.refresh(connection.endpoint(), targets);
        self.performance
            .prune(connection, |target| self.ids.contains_key(target))
            .await;
        let mut notice = None;
        match action {
            Action::List => {}
            Action::Select(args) => {
                let page = find_page(&pages, args.page_id)?;
                let _ = self.track_diagnostics(connection, &page.target_id).await;
                if args.bring_to_front {
                    connection
                        .send(
                            "Target.activateTarget",
                            json!({"targetId":page.target_id}),
                            None,
                        )
                        .await?;
                }
                self.selected = Some(page.id);
            }
            Action::Close(args) => {
                let page = find_page(&pages, args.page_id)?;
                if pages.len() == 1 && !self.playwright {
                    notice = Some(
                        "The last open page cannot be closed. It is fine to keep it open."
                            .to_owned(),
                    );
                } else {
                    let targets = close_target(connection, &page.target_id).await?;
                    pages = self.refresh(connection.endpoint(), targets);
                }
            }
            Action::Resize(args) => {
                let page = find_page(&pages, args.page_id)?;
                resize(connection, page, args).await?;
            }
            Action::New(args) => {
                let (target_id, message) = self.new_page(connection, args).await?;
                let targets = connection.get_targets().await?;
                pages = self.refresh(connection.endpoint(), targets);
                self.selected = self.ids.get(&target_id).copied().or(self.selected);
                notice = message;
            }
            Action::Navigate(page_id, args) => {
                args.validate()?;
                let page = find_page(&pages, page_id)?;
                if self.dialogs.contains_key(&page.target_id) {
                    return Err(browser_error(
                        "Call handle_dialog for this tab before navigating",
                    ));
                }
                let _ = self.track_diagnostics(connection, &page.target_id).await;
                let result = navigation::navigate(connection, &page.target_id, &args).await?;
                notice = self.navigation_notice(&page.target_id, result);
                let targets = connection.get_targets().await?;
                pages = self.refresh(connection.endpoint(), targets);
            }
            Action::HandleDialog(args) => {
                let page = find_page(&pages, args.page_id)?;
                let dialog = self
                    .dialogs
                    .remove(&page.target_id)
                    .ok_or_else(|| browser_error("No navigation dialog is tracked for this tab"))?;
                dialog.handle(connection, args).await?;
                notice = Some("Handled the Chrome dialog.".to_owned());
                let targets = connection.get_targets().await?;
                pages = self.refresh(connection.endpoint(), targets);
            }
            Action::Snapshot(args) => {
                let page = find_page(&pages, args.page_id)?;
                self.require_unblocked(page)?;
                if let Some(path) = &args.file_path {
                    output::check(path)?;
                }
                return page::inspect(connection, &page.target_id, async |connection, frames| {
                    self.snapshots
                        .capture(connection, frames, &page.target_id, args.verbose)
                        .await?
                        .response(None, args.file_path)
                })
                .await;
            }
            Action::Screenshot(args) => {
                let page = find_page(&pages, args.page_id)?;
                self.require_unblocked(page)?;
                return page::inspect(connection, &page.target_id, async |connection, frames| {
                    args.capture(connection, frames, &self.snapshots, &page.target_id)
                        .await
                })
                .await;
            }
            Action::HeapSnapshot(args) => {
                let page = find_page(&pages, args.page_id)?;
                self.require_unblocked(page)?;
                let notice = args.capture(connection, &page.target_id).await?;
                return Ok(CallToolResult::success(vec![ContentBlock::text(notice)]));
            }
            Action::Evaluate(args) => {
                let page = find_page(&pages, args.page_id)?;
                self.require_unblocked(page)?;
                let _ = self.track_diagnostics(connection, &page.target_id).await;
                return args
                    .evaluate(connection, &self.snapshots, &page.target_id)
                    .await;
            }
            Action::Emulate(args) => {
                let page = find_page(&pages, args.page_id)?;
                self.require_unblocked(page)?;
                let settings = args.validate()?;
                let _ = self.track_diagnostics(connection, &page.target_id).await;
                let (state, new_session) = match self.emulation.entry(page.target_id.clone()) {
                    std::collections::hash_map::Entry::Occupied(entry) => (entry.into_mut(), false),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let state = emulation::State::attach(connection, &page.target_id).await?;
                        (entry.insert(state), true)
                    }
                };
                let change = state.configure(connection, settings).await;
                if change.is_err()
                    && new_session
                    && let Some(state) = self.emulation.remove(&page.target_id)
                {
                    let _ = state.detach(connection).await;
                }
                let mut message = "Emulation configured successfully".to_owned();
                if change? {
                    let result =
                        navigation::navigate(connection, &page.target_id, &NavigateArgs::reload())
                            .await?;
                    if let Some(notice) = self.navigation_notice(&page.target_id, result) {
                        message.push('\n');
                        message.push_str(&notice);
                    }
                }
                return Ok(CallToolResult::success(vec![ContentBlock::text(message)]));
            }
            Action::Diagnostics(action) => {
                let page = find_page(&pages, action.page_id())?;
                if action.blocked_by_dialog() {
                    self.require_unblocked(page)?;
                }
                let tab = self.track_diagnostics(connection, &page.target_id).await?;
                return action.run(connection, tab).await;
            }
            Action::TraceStart(args) => {
                let page = find_page(&pages, args.page_id)?;
                self.require_unblocked(page)?;
                let _ = self.track_diagnostics(connection, &page.target_id).await;
                return self
                    .performance
                    .start(connection, page, &mut self.dialogs, args)
                    .await;
            }
            Action::TraceStop(args) => {
                let page = find_page(&pages, args.page_id)?;
                self.require_unblocked(page)?;
                return self.performance.stop(connection, page, args).await;
            }
            Action::TraceInsight(args) => {
                find_page(&pages, args.page_id)?;
                return Ok(self.performance.analyze(args));
            }
            Action::WaitFor(args) => {
                let page = find_page(&pages, args.page_id)?;
                self.require_unblocked(page)?;
                let notice = args.find(connection, &page.target_id).await?;
                return page::inspect(connection, &page.target_id, async |connection, frames| {
                    self.snapshots
                        .capture(connection, frames, &page.target_id, false)
                        .await?
                        .response(Some(&notice), None)
                })
                .await;
            }
            Action::Input(action) => {
                let page = find_page(&pages, action.page_id())?;
                self.require_unblocked(page)?;
                let _ = self.track_diagnostics(connection, &page.target_id).await;
                let outcome = action
                    .execute(connection, &self.snapshots, &page.target_id)
                    .await?;
                if let Some(dialog) = outcome.dialog {
                    self.dialogs.insert(page.target_id.clone(), dialog);
                }
                if outcome.snapshot {
                    return page::inspect(
                        connection,
                        &page.target_id,
                        async |connection, frames| {
                            self.snapshots
                                .capture(connection, frames, &page.target_id, false)
                                .await?
                                .response(Some(&outcome.notice), None)
                        },
                    )
                    .await;
                }
                return Ok(CallToolResult::success(vec![ContentBlock::text(
                    outcome.notice,
                )]));
            }
        }
        Ok(page_result(&pages, self.selected, notice.as_deref()))
    }

    async fn track_diagnostics(
        &mut self,
        connection: &mut Connection,
        target: &str,
    ) -> ToolResult<&diagnostics::Tab> {
        if self
            .diagnostics
            .get(target)
            .is_some_and(|tab| !tab.is_attached(connection))
        {
            self.diagnostics.remove(target);
        }
        match self.diagnostics.entry(target.to_owned()) {
            std::collections::hash_map::Entry::Occupied(entry) => Ok(entry.into_mut()),
            std::collections::hash_map::Entry::Vacant(entry) => {
                Ok(entry
                    .insert(diagnostics::Tab::attach(connection, target, self.playwright).await?))
            }
        }
    }

    fn require_unblocked(&self, page: &Page) -> ToolResult<()> {
        if self.dialogs.contains_key(&page.target_id) {
            return Err(browser_error(
                "Call handle_dialog for this tab before inspecting it",
            ));
        }
        Ok(())
    }

    async fn new_page(
        &mut self,
        connection: &mut Connection,
        args: NewPageArgs,
    ) -> ToolResult<(String, Option<String>)> {
        let navigation = NavigateArgs::for_new_page(args.url, args.timeout);
        navigation.validate()?;
        let mut params = json!({"url":"about:blank","background":args.background});
        let mut fresh_context = None;
        if let Some(name) = args.isolated_context {
            let id = match self.contexts.get(&name) {
                Some(id) => id.clone(),
                None => {
                    let created = connection
                        .send(
                            "Target.createBrowserContext",
                            json!({"disposeOnDetach":true}),
                            None,
                        )
                        .await?;
                    let id = required(&created, "browserContextId")?.to_owned();
                    fresh_context = Some((name, id.clone()));
                    id
                }
            };
            params["browserContextId"] = json!(id);
        }
        let opened = async {
            if let (Some(storage), Some((_, id))) = (&self.playwright_storage, &fresh_context) {
                storage.apply(connection, Some(id)).await?;
            }
            let value = connection.send("Target.createTarget", params, None).await?;
            required(&value, "targetId").map(ToOwned::to_owned)
        }
        .await;
        let result = match opened {
            Ok(target_id) => {
                let _ = self.track_diagnostics(connection, &target_id).await;
                match navigation::navigate(connection, &target_id, &navigation).await {
                    Ok(result) => {
                        if let Some((name, id)) = fresh_context {
                            self.contexts.insert(name, id);
                        }
                        let notice = self.navigation_notice(&target_id, result);
                        return Ok((target_id, notice));
                    }
                    Err(error) => {
                        let _ = close_target(connection, &target_id).await;
                        error
                    }
                }
            }
            Err(error) => error,
        };
        if let Some((_, id)) = fresh_context {
            let _ = timeout(
                Duration::from_secs(2),
                connection.send(
                    "Target.disposeBrowserContext",
                    json!({"browserContextId":id}),
                    None,
                ),
            )
            .await;
        }
        Err(result)
    }

    fn navigation_notice(&mut self, target_id: &str, result: Completion) -> Option<String> {
        match result {
            Completion::Loaded => None,
            Completion::BeforeUnloadAccepted => Some("Accepted a beforeunload dialog.".into()),
            Completion::BeforeUnloadDismissed => {
                Some("Navigation canceled after dismissing a beforeunload dialog.".into())
            }
            Completion::Blocked(dialog) => {
                let notice = format!(
                    "Navigation paused at a {} dialog. Call handle_dialog for this tab.",
                    dialog.kind
                );
                self.dialogs.insert(target_id.to_owned(), dialog);
                Some(notice)
            }
        }
    }
}

fn required<'a>(value: &'a Value, key: &str) -> ToolResult<&'a str> {
    value[key]
        .as_str()
        .ok_or_else(|| browser_error(&format!("Chrome did not return {key}")))
}

async fn close_target(connection: &mut Connection, target_id: &str) -> ToolResult<Vec<Value>> {
    timeout(Duration::from_secs(3), async {
        let response = connection
            .send("Target.closeTarget", json!({"targetId":target_id}), None)
            .await?;
        if response["success"] != true {
            return Err(browser_error("Chrome failed to close the selected tab"));
        }
        loop {
            let targets = connection.get_targets().await?;
            if !targets.iter().any(|target| target["targetId"] == target_id) {
                return Ok(targets);
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| Err(browser_error("Chrome did not confirm that the tab closed")))
}

fn find_page(pages: &[Page], id: f64) -> ToolResult<&Page> {
    pages
        .iter()
        .find(|page| page.id as f64 == id)
        .ok_or_else(|| {
            ToolError::new(
                "TARGET_NOT_FOUND",
                "No page found. Call list_pages to refresh tab IDs.",
            )
        })
}

async fn resize(connection: &mut Connection, page: &Page, args: ResizeArgs) -> ToolResult<()> {
    let width = dimension(args.width, "width")?;
    let height = dimension(args.height, "height")?;
    let window = connection
        .send(
            "Browser.getWindowForTarget",
            json!({"targetId":page.target_id}),
            None,
        )
        .await?;
    let window_id = window["windowId"]
        .as_i64()
        .ok_or_else(|| browser_error("Chrome did not return a window ID for this tab"))?;
    let state = window["bounds"]["windowState"].as_str();
    // Chrome can require two transitions out of fullscreen before a window can be resized.
    let restore_attempts = match state {
        Some("fullscreen") => 2,
        Some("normal") | None => 0,
        _ => 1,
    };
    for _ in 0..restore_attempts {
        connection
            .send(
                "Browser.setWindowBounds",
                json!({"windowId":window_id,"bounds":{"windowState":"normal"}}),
                None,
            )
            .await?;
    }
    connection
        .send(
            "Browser.setContentsSize",
            json!({"windowId":window_id,"width":width,"height":height}),
            None,
        )
        .await?;
    Ok(())
}

fn dimension(value: f64, name: &str) -> ToolResult<i32> {
    if value.fract() != 0.0 || !(1.0..=f64::from(i32::MAX)).contains(&value) {
        return Err(ToolError::invalid(format!(
            "{name} must be a positive Chrome window dimension"
        )));
    }
    Ok(value as i32)
}

fn browser_error(message: &str) -> ToolError {
    ToolError::new("CHROME_TARGET_FAILED", message)
}

fn title(value: &Value) -> String {
    let value = value.as_str().unwrap_or_default();
    if value.chars().count() <= 50 {
        value.to_owned()
    } else {
        format!("{}…", value.chars().take(49).collect::<String>())
    }
}

fn page_result(pages: &[Page], selected: Option<u64>, notice: Option<&str>) -> CallToolResult {
    let mut lines = Vec::new();
    lines.extend(notice.map(str::to_owned));
    lines.push("## Pages".to_owned());
    let mut structured = Vec::with_capacity(pages.len());
    for page in pages {
        let is_selected = selected == Some(page.id);
        let indicator = if is_selected { " [selected]" } else { "" };
        let label = if page.title.is_empty() {
            page.url.clone()
        } else {
            format!("{} ({})", page.title, page.url)
        };
        let mut entry = json!({
            "id":page.id, "url":page.url, "title":page.title, "selected":is_selected
        });
        let mut line = format!("{}: {label}{indicator}", page.id);
        if let Some(context) = &page.isolated_context {
            line.push_str(&format!(" isolatedContext={context}"));
            entry["isolatedContext"] = json!(context);
        }
        lines.push(line);
        structured.push(entry);
    }
    let mut response = CallToolResult::structured(json!({"pages":structured}));
    response.content = vec![ContentBlock::text(lines.join("\n"))];
    response
}

#[cfg(test)]
mod tests {
    mod diagnostics_case;
    mod input_case;
    mod inspection_case;
    mod lighthouse_case;
    mod navigation_case;
    mod performance_case;
    use std::{
        env,
        path::PathBuf,
        process::{Child, Command, Stdio},
        time::Duration,
    };

    use anyhow::{Context, Result, ensure};
    use rmcp::model::{CallToolRequestParams, CallToolResponse};
    use tokio::time::{sleep, timeout};

    use super::*;
    use crate::external::Host;

    #[test]
    fn refresh_keeps_tab_ids_and_rejects_stale_ids_after_browser_restart() {
        let mut tabs = Tabs::default();
        let a = json!({"targetId":"a","type":"page"});
        let b = json!({"targetId":"b","type":"page"});
        let worker = json!({"targetId":"c","type":"service_worker"});
        let prerender = json!({"targetId":"d","type":"page","subtype":"prerender"});
        let pages = tabs.refresh("first", vec![a.clone(), b.clone(), worker, prerender]);
        assert_eq!(pages.len(), 2);
        assert_eq!(tabs.selected, Some(1));
        tabs.selected = Some(2);
        let pages = tabs.refresh("first", vec![b.clone(), a.clone()]);
        assert_eq!(find_page(&pages, 2.0).unwrap().target_id, "b");
        assert_eq!(tabs.selected, Some(2));
        let pages = tabs.refresh("first", vec![a.clone()]);
        assert!(find_page(&pages, 2.0).is_err());
        assert_eq!(tabs.selected, Some(1));
        let pages = tabs.refresh("restarted", vec![b, a]);
        assert!(find_page(&pages, 1.0).is_err());
        assert_eq!(tabs.selected, Some(3));
    }

    async fn start_test_chrome() -> Result<(BrowserProcess, Option<String>)> {
        let chrome = env::var_os("AGENTBRIDGE_TEST_CHROME")
            .context("Set the path to the Chrome executable")?;
        let profile = PathBuf::from(
            env::var_os("AGENTBRIDGE_CHROME_USER_DATA_DIR").context("Use an empty test profile")?,
        );
        ensure!(
            profile.is_absolute() && profile.read_dir()?.next().is_none(),
            "Use an empty, dedicated Chrome test directory"
        );
        let mut command = Command::new(chrome);
        let headed_position = env::var("AGENTBRIDGE_TEST_CHROME_WINDOW_POSITION").ok();
        if let Some(position) = &headed_position {
            command
                .arg(format!("--window-position={position}"))
                .arg("--window-size=820,600");
        } else {
            command.arg("--headless=new");
        }
        command
            .arg(format!("--user-data-dir={}", profile.display()))
            .args([
                "--remote-debugging-port=0",
                "--disable-background-networking",
                "--disable-extensions",
                "--no-proxy-server",
                "--host-resolver-rules=MAP insight.agentbridge.test 127.0.0.1, MAP script.agentbridge-fixture.test 127.0.0.1",
                "--no-first-run",
                "--no-default-browser-check",
                "about:blank",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        let mut child = BrowserProcess(command.spawn()?);
        timeout(Duration::from_secs(20), async {
            loop {
                ensure!(
                    child.0.try_wait()?.is_none(),
                    "Chrome exited during startup"
                );
                if profile_endpoint().is_ok() {
                    break Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await??;
        Ok((child, headed_position))
    }

    #[tokio::test]
    #[ignore = "requires Chrome, an empty test profile and the pinned DevTools processor"]
    async fn positive_insights_on_the_same_chrome_trace() -> Result<()> {
        let (_child, _) = start_test_chrome().await?;
        let root = PathBuf::from(
            env::var_os("AGENTBRIDGE_TEST_EXTERNAL_ROOT").context("Pinned provider fixture")?,
        );
        let config: crate::Config = serde_json::from_value(json!({
            "externalMcp":{"enabled":["chrome-devtools"],"hybridBrowsers":true}
        }))?;
        let host = Host::with_root(&config.external_mcp, &[], &root);
        let pages = call_chrome(&host, "list_pages", json!({})).await;
        let first =
            pages.structured_content.context("Trace fixture tab list")?["pages"][0]["id"].clone();
        performance_case::run(&host, &first, true).await
    }

    #[tokio::test]
    #[ignore = "requires AGENTBRIDGE_TEST_CHROME and an empty AGENTBRIDGE_CHROME_USER_DATA_DIR"]
    async fn native_chrome_devtools_changes_tabs_in_real_chrome() -> Result<()> {
        let (mut child, headed_position) = start_test_chrome().await?;

        timeout(Duration::from_secs(120), async {
            let config: crate::Config = serde_json::from_value(json!({
                "externalMcp":{"enabled":["chrome-devtools"],"nativeChromeDevTools":true}
            }))?;
            let host = match env::var_os("AGENTBRIDGE_TEST_EXTERNAL_ROOT") {
                Some(root) => Host::with_root(&config.external_mcp, &[], std::path::Path::new(&root)),
                None => Host::new(&config.external_mcp, &[]),
            };
            let host = &host;
            let catalog = host.catalogs().await;
            assert_eq!(catalog.len(), 1);
            assert_eq!(catalog[0].tools.len(), 28);
            assert!(catalog[0].error.is_none());
            let call = |tool, input| call_chrome(host, tool, input);
            let inspector = Browser::default();
            let listed = call("list_pages", json!({})).await;
            assert_ne!(listed.is_error, Some(true), "{:?}", listed.content);
            let pages = listed.structured_content.unwrap();
            assert_eq!(pages["pages"].as_array().unwrap().len(), 1);
            let first_id = pages["pages"][0]["id"].clone();
            let guarded = call("close_page", json!({"pageId":first_id})).await;
            assert_ne!(guarded.is_error, Some(true), "{:?}", guarded.content);
            let remaining = guarded.structured_content.unwrap();
            assert_eq!(remaining["pages"].as_array().unwrap().len(), 1);
            assert_eq!(remaining["pages"][0]["id"], first_id);
            assert_eq!(remaining["pages"][0]["selected"], true);

            let tab_url = "data:text/html,<title>AgentBridge test tab</title>";
            let target = inspector
                .with_targets(profile_endpoint, async |connection, _| {
                    connection
                        .send(
                            "Target.createTarget",
                            json!({"url":tab_url,"background":true}),
                            None,
                        )
                        .await
                })
                .await
                .unwrap();
            let id = loop {
                let listed = call("list_pages", json!({}))
                    .await
                    .structured_content
                    .unwrap();
                if let Some(page) = listed["pages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|page| page["title"] == "AgentBridge test tab")
                {
                    break page["id"].clone();
                }
                sleep(Duration::from_millis(50)).await;
            };
            let state = |function: &str| {
                inspector.execute(
                    "ChromeTargetEvaluateCommand",
                    json!({"targetId":target["targetId"],"function":function}),
                )
            };
            if headed_position.is_some() {
                assert_eq!(
                    state("() => document.visibilityState").await.unwrap()["value"],
                    "hidden"
                );
                let selected = call("select_page", json!({"pageId":id})).await;
                assert_ne!(selected.is_error, Some(true), "{:?}", selected.content);
                assert_eq!(
                    state("() => document.visibilityState").await.unwrap()["value"],
                    "hidden"
                );
            }
            let selected = call("select_page", json!({"pageId":id,"bringToFront":true})).await;
            assert_ne!(selected.is_error, Some(true), "{:?}", selected.content);
            assert_eq!(
                selected.structured_content.unwrap()["pages"][1]["selected"],
                true
            );
            if headed_position.is_some() {
                timeout(Duration::from_secs(3), async {
                    while state("() => document.visibilityState").await.unwrap()["value"]
                        != "visible"
                    {
                        sleep(Duration::from_millis(50)).await;
                    }
                })
                .await
                .context("The selected Chrome tab did not come to the foreground")?;
                let position = state("() => [screenX, screenY]").await.unwrap();
                eprintln!(
                    "Chrome tab {id} stayed in the background until bringToFront=true, window at {}",
                    position["value"]
                );
            }
            let invalid = call("resize_page", json!({"pageId":id,"width":0,"height":600})).await;
            assert_eq!(invalid.is_error, Some(true));
            let measurements = [(912, 704, false), (744, 517, true)];
            let read_viewport = || state("() => [innerWidth, innerHeight]");
            for (width, height, maximized) in measurements {
                if maximized {
                    if headed_position.is_none() {
                        break;
                    }
                    inspector
                        .with_targets(profile_endpoint, async |connection, _| {
                            let window = connection
                                .send(
                                    "Browser.getWindowForTarget",
                                    json!({"targetId":target["targetId"]}),
                                    None,
                                )
                                .await?;
                            connection
                                .send(
                                    "Browser.setWindowBounds",
                                    json!({"windowId":window["windowId"],"bounds":{"windowState":"maximized"}}),
                                    None,
                                )
                                .await?;
                            let bounds = connection
                                .send("Browser.getWindowBounds", json!({"windowId":window["windowId"]}), None)
                                .await?;
                            assert_eq!(bounds["bounds"]["windowState"], "maximized");
                            Ok(())
                        })
                        .await
                        .unwrap();
                }
                let before = read_viewport().await.unwrap();
                let resized = call("resize_page", json!({"pageId":id,"width":width,"height":height})).await;
                assert_ne!(resized.is_error, Some(true), "{:?}", resized.content);
                // Chrome reports the rendered CSS viewport after applying OS window bounds.
                let tolerance = if headed_position.is_some() { 2 } else { 0 };
                let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                let viewport = loop {
                    let measured = read_viewport().await.unwrap();
                    let actual = &measured["value"];
                    let actual_width = actual[0].as_u64().expect("viewport width");
                    let actual_height = actual[1].as_u64().expect("viewport height");
                    if actual_width.abs_diff(width) <= tolerance && actual_height.abs_diff(height) <= tolerance {
                        break measured;
                    }
                    ensure!(
                        tokio::time::Instant::now() < deadline,
                        "Requested viewport {width}x{height}; Chrome rendered {actual}"
                    );
                    sleep(Duration::from_millis(50)).await;
                };
                assert_ne!(before["value"], viewport["value"]);
                eprintln!(
                    "Chrome viewport {} -> {} (requested {width}x{height}, started maximized: {maximized})",
                    before["value"], viewport["value"]
                );
            }

            let closed = call("close_page", json!({"pageId":id})).await;
            assert_ne!(closed.is_error, Some(true), "{:?}", closed.content);
            let pages = closed.structured_content.unwrap();
            assert_eq!(pages["pages"].as_array().unwrap().len(), 1);
            assert_eq!(pages["pages"][0]["id"], first_id);
            assert_eq!(pages["pages"][0]["selected"], true);
            let stale = call("select_page", json!({"pageId":id})).await;
            assert_eq!(stale.is_error, Some(true));
            eprintln!("Chrome closed tab {id}, retained tab {first_id}, and rejected the stale ID");
            diagnostics_case::run(host).await?;
            lighthouse_case::legacy_contract().await?;
            crate::external::test_hybrid_chrome().await?;
            performance_case::run(host, &first_id, false).await?;
            navigation_case::run(host, &inspector, headed_position.is_some()).await?;
            inspection_case::run(host).await?;
            input_case::run(host, &inspector).await?;
            let _ = inspector
                .with_targets(profile_endpoint, async |connection, _| {
                    connection.send("Browser.close", json!({}), None).await
                })
                .await;
            while child.0.try_wait()?.is_none() {
                sleep(Duration::from_millis(50)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    async fn call_chrome(host: &Host, tool: &str, input: Value) -> CallToolResult {
        let request = CallToolRequestParams::new(format!("chrome-devtools.{tool}"))
            .with_arguments(input.as_object().unwrap().clone());
        match host.call(request).await.unwrap() {
            CallToolResponse::Complete(result) => result,
            _ => panic!("Chrome tools return synchronous results"),
        }
    }

    struct BrowserProcess(Child);

    impl Drop for BrowserProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}
