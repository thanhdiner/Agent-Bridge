use std::time::{Duration, Instant};

#[path = "uia_session.rs"]
pub(crate) mod session;

#[path = "uia_actions.rs"]
mod actions;

use serde::Deserialize;
use serde_json::{Value, json};
use windows::{
    Win32::{
        Foundation::HWND,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::Accessibility::*,
    },
    core::Interface,
};

use crate::{
    desktop,
    tools::{ToolError, ToolResult, parse, within},
};

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Selector {
    automation_id: Option<String>,
    name: Option<String>,
    name_contains: Option<String>,
    control_type: Option<String>,
    occurrence_index: i32,
}

impl Selector {
    pub fn has_filter(&self) -> bool {
        [
            &self.automation_id,
            &self.name,
            &self.name_contains,
            &self.control_type,
        ]
        .into_iter()
        .flatten()
        .any(|value| !value.trim().is_empty())
    }

    fn matches(&self, node: &Value) -> bool {
        let name = node["name"].as_str().unwrap_or_default();
        let id = node["automationId"].as_str().unwrap_or_default();
        let class = node["controlType"].as_str().unwrap_or_default();
        self.automation_id
            .as_ref()
            .is_none_or(|needle| needle.is_empty() || id.eq_ignore_ascii_case(needle))
            && self.name.as_ref().is_none_or(|needle| {
                needle.is_empty() || name.to_lowercase() == needle.to_lowercase()
            })
            && self
                .name_contains
                .as_ref()
                .is_none_or(|needle| name.to_lowercase().contains(&needle.to_lowercase()))
            && self.control_type.as_ref().is_none_or(|needle| {
                needle.is_empty()
                    || class
                        .eq_ignore_ascii_case(needle.strip_prefix("ControlType.").unwrap_or(needle))
            })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    expected_process_id: Option<u32>,
    window_handle: String,
    max_depth: Option<i32>,
    max_nodes: Option<i32>,
    max_results: Option<i32>,
    focus_window: Option<bool>,
    #[serde(flatten)]
    selector: Selector,
}

struct Com;

impl Com {
    fn enter() -> ToolResult<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|err| desktop::os("UI_AUTOMATION_UNAVAILABLE", err))?;
        Ok(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

struct Tree {
    walker: IUIAutomationTreeWalker,
    max_depth: i32,
    limit: i32,
    seen: i32,
    truncated: bool,
    deadline: Instant,
}

impl Tree {
    fn new(automation: &IUIAutomation, max_depth: i32, limit: i32) -> ToolResult<Self> {
        let walker = unsafe { automation.ControlViewWalker() }.map_err(failed)?;
        Ok(Self {
            walker,
            max_depth,
            limit,
            seen: 0,
            truncated: false,
            deadline: Instant::now() + Duration::from_secs(5),
        })
    }

    fn exhausted(&mut self) -> bool {
        if self.seen >= self.limit || Instant::now() >= self.deadline {
            self.truncated = true;
            return true;
        }
        false
    }

    fn collect(&mut self, element: &IUIAutomationElement, depth: i32) -> Value {
        self.seen += 1;
        let mut node = describe(element);
        let mut children = Vec::new();
        if !self.exhausted() {
            let mut next = unsafe { self.walker.GetFirstChildElement(element) };
            if depth == self.max_depth {
                self.truncated |= next.is_ok();
            } else {
                while let Ok(child) = next {
                    if self.exhausted() {
                        break;
                    }
                    children.push(self.collect(&child, depth + 1));
                    next = unsafe { self.walker.GetNextSiblingElement(&child) };
                }
            }
        }
        node["children"] = json!(children);
        node
    }

    fn visit(
        &mut self,
        element: &IUIAutomationElement,
        depth: i32,
        visit: &mut impl FnMut(&IUIAutomationElement, Value, i32) -> bool,
    ) -> bool {
        if self.exhausted() {
            return false;
        }
        self.seen += 1;
        if !visit(element, describe(element), depth) {
            return false;
        }
        let mut next = unsafe { self.walker.GetFirstChildElement(element) };
        if depth == self.max_depth {
            self.truncated |= next.is_ok();
        } else {
            while let Ok(child) = next {
                if !self.visit(&child, depth + 1, visit) {
                    return false;
                }
                next = unsafe { self.walker.GetNextSiblingElement(&child) };
            }
        }
        true
    }
}

pub fn execute(command: &str, args: Value) -> ToolResult {
    if !matches!(
        command,
        "UiTreeCommand" | "UiFindCommand" | "UiClickCommand"
    ) {
        return actions::execute(command, args);
    }
    let args: Args = parse(args)?;
    let window = desktop::handle(&args.window_handle)?;
    desktop::guard_pid(window, args.expected_process_id)?;
    let process = desktop::pid(window);
    let _com = Com::enter()?;
    let automation = automation()?;
    let root = unsafe { automation.ElementFromHandle(window) }.map_err(failed)?;
    match command {
        "UiTreeCommand" => {
            let max_nodes = within(args.max_nodes.unwrap_or(500), 1, 1500, "maxNodes")?;
            let depth = within(args.max_depth.unwrap_or(6), 0, 16, "maxDepth")?;
            let mut tree = Tree::new(&automation, depth, max_nodes)?;
            let node = tree.collect(&root, 0);
            Ok(
                json!({"windowHandle":desktop::hex(window),"processId":process,"root":node,
                "nodeCount":tree.seen,"maxDepth":depth,"maxNodes":max_nodes,"truncated":tree.truncated}),
            )
        }
        "UiFindCommand" => {
            if !args.selector.has_filter() {
                return Err(ToolError::invalid("Provide a control selector"));
            }
            let max_results =
                within(args.max_results.unwrap_or(50), 1, 200, "maxResults")? as usize;
            let depth = within(args.max_depth.unwrap_or(8), 0, 16, "maxDepth")?;
            let mut tree = Tree::new(&automation, depth, 1500)?;
            let mut hits = Vec::new();
            let mut more = false;
            tree.visit(&root, 0, &mut |element, mut node, depth| {
                if args.selector.matches(&node) {
                    if hits.len() == max_results {
                        more = true;
                        return false;
                    }
                    let mut patterns = Vec::new();
                    if unsafe {
                        element
                            .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    }
                    .is_ok()
                    {
                        patterns.push("Invoke");
                    }
                    if unsafe {
                        element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    }
                    .is_ok()
                    {
                        patterns.push("Value");
                    }
                    node["patterns"] = json!(patterns);
                    node["depth"] = json!(depth);
                    node["occurrenceIndex"] = json!(hits.len());
                    hits.push(node);
                }
                true
            });
            Ok(
                json!({"windowHandle":desktop::hex(window),"processId":process,"matches":hits,
                "found":!hits.is_empty(),"absent":hits.is_empty() && !tree.truncated && !more,"count":hits.len(),"visitedNodes":tree.seen,"maxDepth":depth,"maxResults":max_results,
                "truncated":tree.truncated || more}),
            )
        }
        "UiClickCommand" => {
            let (element, mut node) = select(&automation, &root, &args.selector)?;
            verify_target(&element, window)?;
            let focus = args.focus_window.unwrap_or(true);
            if focus {
                desktop::focus(window)?;
            }
            verify_target(&element, window)?;
            if desktop::pid(window) != process {
                return Err(ToolError::new(
                    "WINDOW_GUARD_MISMATCH",
                    "Window process changed",
                ));
            }
            if focus {
                desktop::require_foreground(window)?;
            }
            desktop::shell::require_input_desktop(&[window])?;
            node["clickMethod"] = json!(activate(&element)?);
            node["windowHandle"] = json!(desktop::hex(window));
            node["occurrenceIndex"] = json!(args.selector.occurrence_index);
            Ok(node)
        }
        _ => Err(ToolError::new(
            "UNSUPPORTED_COMMAND",
            "UI Automation command is unavailable",
        )),
    }
}

fn activate(element: &IUIAutomationElement) -> ToolResult<&'static str> {
    let failure = |operation: &str, error: windows::core::Error| {
        ToolError::new(
            "UI_CLICK_FAILED",
            format!(
                "{operation}: {error} (HRESULT 0x{:08X})",
                error.code().0 as u32
            ),
        )
    };
    // Selecting a tab is a SelectionItem operation, even if the provider also advertises Invoke.
    let selection =
        if unsafe { element.CurrentControlType() }.map_err(failed)? == UIA_TabItemControlTypeId {
            match unsafe {
                element.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                )
            } {
                Ok(pattern) => Some(pattern),
                // Some providers return a null pattern with S_OK.
                Err(error) if matches!(error.code().0 as u32, 0 | UIA_E_NOTSUPPORTED) => None,
                Err(error) => return Err(failure("Get tab selection pattern", error)),
            }
        } else {
            None
        };
    if let Some(item) = selection {
        let is_selected = || unsafe { item.CurrentIsSelected() }.map(|value| value.as_bool());
        if !is_selected().map_err(|error| failure("Read tab selection", error))? {
            unsafe { item.Select() }.map_err(|error| failure("Select tab", error))?;
        }
        let deadline = Instant::now() + Duration::from_millis(400);
        loop {
            if is_selected().map_err(|error| failure("Verify tab selection", error))? {
                return Ok("SelectionItem");
            }
            if Instant::now() >= deadline {
                return Err(ToolError::new(
                    "UI_CLICK_FAILED",
                    "Tab did not become selected after SelectionItem.Select",
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let invoke =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }
            .map_err(|error| failure("Control does not expose Invoke", error))?;
    unsafe { invoke.Invoke() }.map_err(|error| failure("Invoke control", error))?;
    Ok("Invoke")
}

pub(crate) fn request_window_focus(window: HWND) -> ToolResult<()> {
    let _com = Com::enter()?;
    let automation = automation()?;
    let element = unsafe { automation.ElementFromHandle(window) }.map_err(failed)?;
    verify_target(&element, window)?;
    unsafe { element.SetFocus() }.map_err(failed)
}

pub fn focus_control(window: HWND, selector: &Selector) -> ToolResult<Value> {
    let _com = Com::enter()?;
    let automation = automation()?;
    let root = unsafe { automation.ElementFromHandle(window) }.map_err(failed)?;
    let (element, mut node) = select(&automation, &root, selector)?;
    verify_target(&element, window)?;
    unsafe { element.SetFocus() }.map_err(|error| desktop::os("UI_FOCUS_FAILED", error))?;
    let focused = unsafe { automation.GetFocusedElement() }.map_err(failed)?;
    if !unsafe { automation.CompareElements(&element, &focused) }
        .map_err(failed)?
        .as_bool()
    {
        return Err(ToolError::new(
            "UI_FOCUS_VERIFICATION_FAILED",
            "Selected control did not receive keyboard focus",
        ));
    }
    node["occurrenceIndex"] = json!(selector.occurrence_index);
    Ok(node)
}

pub fn focused_control(window: HWND) -> ToolResult<Value> {
    let _com = Com::enter()?;
    let automation = automation()?;
    let element = unsafe { automation.GetFocusedElement() }.map_err(failed)?;
    verify_target(&element, window)?;
    Ok(describe(&element))
}

fn verify_target(element: &IUIAutomationElement, window: HWND) -> ToolResult<()> {
    let process = unsafe { element.CurrentProcessId() }.map_err(failed)?;
    if process <= 0 || process as u32 != desktop::pid(window) {
        return Err(ToolError::new(
            "WINDOW_GUARD_MISMATCH",
            "Control belongs to a different process",
        ));
    }
    Ok(())
}

fn automation() -> ToolResult<IUIAutomation> {
    let automation: IUIAutomation2 =
        unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }
            .map_err(|error| desktop::os("UI_AUTOMATION_UNAVAILABLE", error))?;
    unsafe {
        automation.SetConnectionTimeout(1000).map_err(failed)?;
        automation.SetTransactionTimeout(1500).map_err(failed)?;
    }
    automation.cast().map_err(failed)
}

fn select(
    automation: &IUIAutomation,
    root: &IUIAutomationElement,
    selector: &Selector,
) -> ToolResult<(IUIAutomationElement, Value)> {
    if !selector.has_filter() {
        return Err(ToolError::invalid("Provide a control selector"));
    }
    within(selector.occurrence_index, 0, 1000, "occurrenceIndex")?;
    let mut seen = 0;
    let mut hit = None;
    let mut tree = Tree::new(automation, 16, 1500)?;
    tree.visit(root, 0, &mut |element, node, _| {
        if selector.matches(&node) {
            if seen == selector.occurrence_index {
                hit = Some((element.clone(), node));
                return false;
            }
            seen += 1;
        }
        true
    });
    hit.ok_or_else(|| {
        ToolError::new(
            "UI_ELEMENT_NOT_FOUND",
            "Control not found in the bounded UI Automation tree",
        )
    })
}

fn failed(error: windows::core::Error) -> ToolError {
    desktop::os("UI_AUTOMATION_FAILED", error)
}

fn describe(element: &IUIAutomationElement) -> Value {
    unsafe {
        let password = element
            .CurrentIsPassword()
            .map_or(true, |value| value.as_bool());
        let name = if password {
            String::new()
        } else {
            element
                .CurrentName()
                .map(|name| name.to_string())
                .unwrap_or_default()
        };
        let id = element
            .CurrentAutomationId()
            .map(|id| id.to_string())
            .unwrap_or_default();
        let class = element
            .CurrentControlType()
            .map(|kind| type_name(kind.0))
            .unwrap_or("Unknown");
        let enabled = element
            .CurrentIsEnabled()
            .is_ok_and(|value| value.as_bool());
        let area = element.CurrentBoundingRectangle().unwrap_or_default();
        json!({"name":name.chars().take(500).collect::<String>(),"automationId":id.chars().take(1000).collect::<String>(),
            "controlType":class,"bounds":desktop::bounds(area),"enabled":enabled,
            "isPassword":password,"valueTruncated":false,"value":null})
    }
}

fn type_name(id: i32) -> &'static str {
    const TYPES: &[&str] = &[
        "Button",
        "Calendar",
        "CheckBox",
        "ComboBox",
        "Edit",
        "Hyperlink",
        "Image",
        "ListItem",
        "List",
        "Menu",
        "MenuBar",
        "MenuItem",
        "ProgressBar",
        "RadioButton",
        "ScrollBar",
        "Slider",
        "Spinner",
        "StatusBar",
        "Tab",
        "TabItem",
        "Text",
        "ToolBar",
        "ToolTip",
        "Tree",
        "TreeItem",
        "Custom",
        "Group",
        "Thumb",
        "DataGrid",
        "DataItem",
        "Document",
        "SplitButton",
        "Window",
        "Pane",
        "Header",
        "HeaderItem",
        "Table",
        "TitleBar",
        "Separator",
        "SemanticZoom",
        "AppBar",
    ];
    TYPES
        .get(id.saturating_sub(50000) as usize)
        .copied()
        .unwrap_or("Unknown")
}
