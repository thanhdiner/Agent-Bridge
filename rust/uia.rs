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
    #[serde(default)]
    compact: bool,
    offset: Option<usize>,
    limit: Option<i32>,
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

const ACTIONS: [UIA_PROPERTY_ID; 5] = [
    UIA_IsInvokePatternAvailablePropertyId,
    UIA_IsSelectionItemPatternAvailablePropertyId,
    UIA_IsTogglePatternAvailablePropertyId,
    UIA_IsExpandCollapsePatternAvailablePropertyId,
    UIA_IsValuePatternAvailablePropertyId,
];

fn node_cache(a: &IUIAutomation) -> ToolResult<IUIAutomationCacheRequest> {
    unsafe {
        let cache = a.CreateCacheRequest().map_err(failed)?;
        for property in [
            UIA_ControlTypePropertyId,
            UIA_NamePropertyId,
            UIA_AutomationIdPropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsPasswordPropertyId,
            UIA_IsKeyboardFocusablePropertyId,
            UIA_BoundingRectanglePropertyId,
        ]
        .into_iter()
        .chain(ACTIONS)
        {
            cache.AddProperty(property).map_err(failed)?;
        }
        Ok(cache)
    }
}

struct Tree {
    cache: Option<IUIAutomationCacheRequest>,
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
            cache: None,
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
        if !visit(element, describe_node(element, self.cache.is_some()), depth) {
            return false;
        }
        let mut next = unsafe {
            match &self.cache {
                Some(c) => self.walker.GetFirstChildElementBuildCache(element, c),
                None => self.walker.GetFirstChildElement(element),
            }
        };
        if depth == self.max_depth {
            self.truncated |= next.is_ok();
        } else {
            while let Ok(child) = next {
                if !self.visit(&child, depth + 1, visit) {
                    return false;
                }
                next = unsafe {
                    match &self.cache {
                        Some(c) => self.walker.GetNextSiblingElementBuildCache(&child, c),
                        None => self.walker.GetNextSiblingElement(&child),
                    }
                };
            }
        }
        true
    }
}

// Preserve every selector and guard. Bounds references always point to a
// concrete rectangle on the same page, even if an ancestor was filtered.
#[derive(Default)]
struct BoundsIndex(std::collections::HashMap<[i64; 4], usize>);
impl BoundsIndex {
    fn shrink(&mut self, node: &mut Value, index: usize) {
        let fields = node.as_object_mut().unwrap();
        fields.retain(|k, v| match k.as_str() {
            "name" | "automationId" => v != "",
            "enabled" => v != true,
            "valueTruncated" | "isPassword" => v != false,
            "value" => !v.is_null(),
            _ => true,
        });
        let Some(b) = fields.get("bounds") else {
            return;
        };
        let key = ["x", "y", "width", "height"].map(|k| b[k].as_i64());
        if let [Some(x), Some(y), Some(w), Some(h)] = key {
            let first = *self.0.entry([x, y, w, h]).or_insert(index);
            if first != index {
                fields.remove("bounds");
                fields.insert("boundsRef".into(), json!(first));
            }
        }
    }
}

fn relevant(element: &IUIAutomationElement, node: &Value) -> bool {
    if node["name"] != "" || node["isPassword"] == true {
        return true;
    }
    // Query cached capabilities even on custom/Pane nodes. Preserve
    // unlabelled controls if a provider omits its action properties.
    if matches!(
        node["controlType"].as_str(),
        Some(
            "Button"
                | "Edit"
                | "CheckBox"
                | "RadioButton"
                | "ComboBox"
                | "TabItem"
                | "ListItem"
                | "TreeItem"
                | "MenuItem"
                | "Hyperlink"
                | "Slider"
                | "SplitButton"
                | "Spinner"
                | "Thumb"
                | "ScrollBar"
                | "DataItem"
        )
    ) {
        return true;
    }
    unsafe {
        element
            .CachedIsKeyboardFocusable()
            .is_ok_and(|v| v.as_bool())
            || ACTIONS.iter().any(|id| {
                element
                    .GetCachedPropertyValue(*id)
                    .is_ok_and(|v| bool::try_from(&v) == Ok(true))
            })
    }
}

fn compact_page(tree: &mut Tree, root: &IUIAutomationElement, args: &Args) -> ToolResult {
    let limit = within(args.limit.unwrap_or(1500), 1, 1500, "limit")? as usize;
    let offset = args.offset.unwrap_or_default();
    let mut parents = Vec::<Option<usize>>::new();
    let mut matched = 0;
    let mut nodes = vec![];
    let mut more = false;
    let mut bounds = BoundsIndex::default();
    tree.visit(root, 0, &mut |element, mut node, depth| {
        parents.truncate(depth as usize);
        let parent = parents.last().copied().flatten();
        if !args.selector.matches(&node) || !relevant(element, &node) {
            parents.push(parent);
            return true;
        }
        if nodes.len() == limit {
            more = true;
            return false;
        }
        parents.push(Some(matched));
        matched += 1;
        if matched <= offset {
            return true;
        }
        if let Some(i) = parent {
            node["parent"] = json!(i);
        }
        bounds.shrink(&mut node, nodes.len());
        nodes.push(node);
        true
    });
    let mut out = json!({"nodes":nodes,"offset":offset,"nodeCount":nodes.len(),"visitedNodes":tree.seen,
        "maxDepth":tree.max_depth,"maxNodes":tree.limit,"truncated":tree.truncated||more,"scanTruncated":tree.truncated});
    if more {
        out["nextOffset"] = json!(matched)
    }
    Ok(out)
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
    let cache = if args.compact {
        Some(node_cache(&automation)?)
    } else {
        None
    };
    let root = unsafe {
        match &cache {
            Some(c) => automation.ElementFromHandleBuildCache(window, c),
            None => automation.ElementFromHandle(window),
        }
    }
    .map_err(failed)?;
    match command {
        "UiTreeCommand" => {
            let max_nodes = within(args.max_nodes.unwrap_or(500), 1, 1500, "maxNodes")?;
            let depth = within(args.max_depth.unwrap_or(6), 0, 16, "maxDepth")?;
            let mut tree = Tree::new(&automation, depth, max_nodes)?;
            if args.compact {
                tree.cache = cache;
                let mut data = compact_page(&mut tree, &root, &args)?;
                data["windowHandle"] = json!(desktop::hex(window));
                data["processId"] = json!(process);
                return Ok(data);
            }
            if args.selector.has_filter() || args.limit.is_some() || args.offset.is_some() {
                return Err(ToolError::invalid(
                    "Tree filters and pagination require compact=true",
                ));
            }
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
            tree.cache = cache;
            let mut hits = Vec::new();
            let offset = args.offset.unwrap_or_default();
            let mut matched = 0;
            let mut bounds = BoundsIndex::default();
            let mut more = false;
            tree.visit(&root, 0, &mut |element, mut node, depth| {
                if args.selector.matches(&node) {
                    if matched < offset {
                        matched += 1;
                        return true;
                    }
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
                    node["occurrenceIndex"] = json!(matched);
                    matched += 1;
                    if args.compact {
                        bounds.shrink(&mut node, hits.len());
                    }
                    hits.push(node);
                }
                true
            });
            let mut data = json!({"windowHandle":desktop::hex(window),"processId":process,"matches":hits,
                "found":matched>0,"absent":matched==0 && !tree.truncated && !more,"count":hits.len(),"visitedNodes":tree.seen,"maxDepth":depth,"maxResults":max_results,
                "truncated":tree.truncated || more});
            if args.compact || args.offset.is_some() {
                data["scanTruncated"] = json!(tree.truncated);
                if more {
                    data["nextOffset"] = json!(matched);
                }
            }
            Ok(data)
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
    select_checked(automation, root, selector, false)
}
fn select_checked(
    automation: &IUIAutomation,
    root: &IUIAutomationElement,
    selector: &Selector,
    require_absence_proof: bool,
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
    if require_absence_proof && hit.is_none() && tree.truncated {
        return Err(ToolError::new(
            "UI_SCAN_TRUNCATED",
            "Cannot confirm absence in a truncated UI tree",
        ));
    }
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
    describe_node(element, false)
}

fn describe_node(element: &IUIAutomationElement, cached: bool) -> Value {
    macro_rules! get {
        ($cached:ident,$current:ident) => {
            if cached {
                element.$cached()
            } else {
                element.$current()
            }
        };
    }
    unsafe {
        let password =
            get!(CachedIsPassword, CurrentIsPassword).map_or(true, |value| value.as_bool());
        let name = if password {
            String::new()
        } else {
            get!(CachedName, CurrentName)
                .map(|name| name.to_string())
                .unwrap_or_default()
        };
        let id = get!(CachedAutomationId, CurrentAutomationId)
            .map(|id| id.to_string())
            .unwrap_or_default();
        let class = get!(CachedControlType, CurrentControlType)
            .map(|kind| type_name(kind.0))
            .unwrap_or("Unknown");
        let enabled = get!(CachedIsEnabled, CurrentIsEnabled).is_ok_and(|value| value.as_bool());
        let area = get!(CachedBoundingRectangle, CurrentBoundingRectangle).unwrap_or_default();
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

#[cfg(test)]
#[test]
fn compact_preserves_decisions() {
    let mut index = BoundsIndex::default();
    let mut n = json!({"bounds":{"x":0,"y":0,"width":5,"height":4},"name":"","automationId":"keep",
        "enabled":false,"isPassword":true,"value":null,"valueTruncated":false,"occurrenceIndex":2});
    index.shrink(&mut n, 0);
    assert!(n["bounds"].is_object());
    index.shrink(&mut n, 1);
    assert_eq!(
        n,
        json!({"boundsRef":0,"automationId":"keep","enabled":false,"isPassword":true,"occurrenceIndex":2})
    );
}
