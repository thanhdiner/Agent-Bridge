use super::*;
use windows::Win32::UI::Accessibility::{
    ExpandCollapseState_Collapsed as COLLAPSED, ExpandCollapseState_Expanded as EXPANDED,
    ExpandCollapseState_LeafNode as LEAF, ExpandCollapseState_PartiallyExpanded as PARTIAL,
    ToggleState_Indeterminate as INDETERMINATE, ToggleState_Off as OFF, ToggleState_On as ON,
};
use windows::core::BSTR;

pub(super) fn execute(command: &str, input: Value) -> ToolResult {
    let args: Args = parse(input.clone())?;
    let window = desktop::handle(&args.window_handle)?;
    desktop::guard_pid(window, args.expected_process_id)?;
    let _com = Com::enter()?;
    let automation = automation()?;
    if command == "UiWaitCommand" {
        return wait(&automation, window, &args.selector, &input);
    }
    let root = unsafe { automation.ElementFromHandle(window) }.map_err(failed)?;
    if command == "FileDialogSetPathCommand" {
        return file_dialog(&automation, &root, window, &args, &input);
    }
    let (element, mut node) = if command == "UiScrollCommand" && !args.selector.has_filter() {
        (root.clone(), describe(&root))
    } else {
        select(&automation, &root, &args.selector)?
    };
    verify_target(&element, window)?;
    node["windowHandle"] = json!(desktop::hex(window));
    node["processId"] = json!(desktop::pid(window));
    node["occurrenceIndex"] = json!(args.selector.occurrence_index);
    let action = input["action"].as_str().unwrap_or(match command {
        "UiRangeValueCommand" => "get",
        "UiSelectCommand" | "UiGridSelectCommand" => "select",
        _ => "toggle",
    });
    let mutate = matches!(
        command,
        "UiFocusCommand"
            | "UiSetValueCommand"
            | "UiToggleCommand"
            | "UiExpandCollapseCommand"
            | "UiSelectCommand"
            | "UiScrollCommand"
            | "UiGridSelectCommand"
    ) || (command == "UiRangeValueCommand" && action != "get");
    let was_minimized =
        unsafe { windows::Win32::UI::WindowsAndMessaging::IsIconic(window) }.as_bool();
    let foreground = args.focus_window.unwrap_or(mutate);
    if foreground {
        desktop::focus(window)?;
    }
    if mutate && node["enabled"] != true {
        return Err(ToolError::new(
            "UI_ELEMENT_DISABLED",
            "The selected control is disabled",
        ));
    }
    if mutate && matches!(command, "UiSetValueCommand" | "UiRangeValueCommand") {
        desktop::guard_pid(window, args.expected_process_id)?;
        desktop::shell::require_input_desktop(&[window])?;
        verify_target(&element, window)?;
        if foreground {
            desktop::require_foreground(window)?;
        }
    }
    match command {
        "UiFocusCommand" => {
            let before = focused(&element);
            unsafe { element.SetFocus() }.map_err(failed)?;
            let active = unsafe { automation.GetFocusedElement() }.map_err(failed)?;
            let verified = unsafe { automation.CompareElements(&element, &active) }
                .map_err(failed)?
                .as_bool();
            merge(
                &mut node,
                json!({"focusedBefore":before,"focusedAfter":verified,"verified":verified,
                "keyboardFocusable":unsafe { element.CurrentIsKeyboardFocusable() }.is_ok_and(|x| x.as_bool()),
                "focusMethod":"SetFocus","scrolledIntoView":false,"wasMinimized":was_minimized,
                "restored":was_minimized && foreground,"isForeground":desktop::require_foreground(window).is_ok()}),
            );
        }
        "UiGetStateCommand" => {
            let selected = selected(&element);
            let checked = toggle_state(&element);
            let expanded = expanded_state(&element);
            merge(
                &mut node,
                json!({"selected":selected,"checked":checked.and_then(|state| match state {
                ON=>Some(true), OFF=>Some(false), _=>None }),
                "checkState":checked.map(toggle_name), "expanded":expanded.and_then(|state| match state {
                EXPANDED|PARTIAL=>Some(true), COLLAPSED=>Some(false), _=>None }),
                "expandCollapseState":expanded.map(expand_name),"focused":focused(&element),
                "keyboardFocusable":unsafe { element.CurrentIsKeyboardFocusable() }.is_ok_and(|x| x.as_bool()),
                "offscreen":unsafe { element.CurrentIsOffscreen() }.is_ok_and(|x| x.as_bool())}),
            );
        }
        "UiGetValueCommand" => merge(&mut node, value_fields(&element, 65_536)),
        "UiSetValueCommand" => merge(&mut node, set_value(&element, &input, window, foreground)?),
        "UiGetTextCommand" => merge(&mut node, read_text(&element, &input)?),
        "UiToggleCommand" => merge(&mut node, toggle(&element, action)?),
        "UiExpandCollapseCommand" => merge(&mut node, expand(&element, action)?),
        "UiSelectCommand" => merge(&mut node, change_selection(&element, action)?),
        "UiRangeValueCommand" => merge(&mut node, range(&element, action, &input)?),
        "UiScrollCommand" => merge(&mut node, scroll(&element, &input)?),
        "UiGridReadCommand" => merge(&mut node, grid_read(&element, window, &input)?),
        "UiGridSelectCommand" => {
            return grid_select(&element, window, node, &input, action, foreground);
        }
        _ => {
            return Err(ToolError::new(
                "UNSUPPORTED_COMMAND",
                "Unknown UI Automation action",
            ));
        }
    }
    Ok(node)
}

fn file_dialog(
    automation: &IUIAutomation,
    root: &IUIAutomationElement,
    window: HWND,
    args: &Args,
    input: &Value,
) -> ToolResult {
    let path = input["path"]
        .as_str()
        .filter(|path| !path.trim().is_empty())
        .ok_or_else(|| ToolError::invalid("path is required"))?;
    let length = path.encode_utf16().count();
    if length > 32_767 || path.chars().any(char::is_control) {
        return Err(ToolError::invalid(
            "path exceeds 32767 characters or contains control characters",
        ));
    }
    if args.focus_window.unwrap_or(true) {
        desktop::focus(window)?;
    }
    let process = desktop::pid(window);
    let explicit = args.selector.has_filter();
    let (item, mut node) =
        if explicit {
            select(automation, root, &args.selector)?
        } else {
            let class = unsafe { root.CurrentClassName() }
                .map_or_else(|_| String::new(), |name| name.to_string());
            let root_bounds = unsafe { root.CurrentBoundingRectangle() }.unwrap_or_default();
            let mut tree = Tree::new(automation, 16, 1500)?;
            let mut best = None;
            tree.visit(root, 0, &mut |item, node, depth| {
                if depth == 0
                    || node["controlType"] != "Edit"
                    || node["enabled"] != true
                    || node["isPassword"] == true
                    || verify_target(item, window).is_err()
                    || unsafe { item.CurrentIsOffscreen() }.map_or(true, |state| state.as_bool())
                {
                    return true;
                }
                let id = node["automationId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let name = node["name"].as_str().unwrap_or_default().to_lowercase();
                let semantic = if id == "1148" {
                    1000
                } else if id.contains("filename") || id.contains("file_name") {
                    800
                } else if name.contains("file name") || name.contains("filename") {
                    700
                } else {
                    0
                };
                if semantic == 0 && class != "#32770" {
                    return true;
                }
                if let Ok(value) = get::<IUIAutomationValuePattern>(item, UIA_ValuePatternId)
                    && unsafe { value.CurrentIsReadOnly() }.is_ok_and(|value| !value.as_bool())
                {
                    let bounds = unsafe { item.CurrentBoundingRectangle() }.unwrap_or_default();
                    let score = semantic
                        + 50 * i32::from(
                            bounds.top
                                >= root_bounds.top + (root_bounds.bottom - root_bounds.top) / 2,
                        )
                        + 25 * i32::from(bounds.right - bounds.left >= 150);
                    if best.as_ref().is_none_or(|(current, _, _)| score > *current) {
                        best = Some((score, item.clone(), node));
                    }
                }
                true
            });
            let (_, item, node) = best.ok_or_else(|| ToolError::new("FILE_DIALOG_FIELD_NOT_FOUND",
            "No writable file-name field was found. Supply the control's automationId or name."))?;
            (item, node)
        };
    verify_target(&item, window)?;
    if node["enabled"] != true || node["controlType"] != "Edit" || password(&item) {
        return Err(ToolError::new(
            "FILE_DIALOG_PATH_SET_FAILED",
            "The selected control is not a writable file-name edit",
        ));
    }
    let writer: IUIAutomationValuePattern = get(&item, UIA_ValuePatternId)?;
    if unsafe { writer.CurrentIsReadOnly() }
        .map_err(failed)?
        .as_bool()
    {
        return Err(ToolError::new(
            "UI_CONTROL_READ_ONLY",
            "The file-name field is read-only",
        ));
    }
    if args.focus_window.unwrap_or(true) || input["submit"] == true {
        unsafe { item.SetFocus() }.map_err(failed)?;
    }
    unsafe { writer.SetValue(&BSTR::from(path)) }.map_err(failed)?;
    let verified = (0..10).any(|attempt| {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(40));
        }
        unsafe { writer.CurrentValue() }.is_ok_and(|value| value.to_string() == path)
    });
    if !verified {
        return Err(ToolError::new(
            "FILE_DIALOG_PATH_VERIFICATION_FAILED",
            "The file-name field did not retain the path",
        ));
    }
    let submit = input["submit"] == true;
    if submit {
        let focused = unsafe { automation.GetFocusedElement() }.map_err(failed)?;
        if !unsafe { automation.CompareElements(&item, &focused) }
            .map_err(failed)?
            .as_bool()
        {
            return Err(ToolError::new(
                "UI_FOREGROUND_MISMATCH",
                "The file-name field lost focus before submission",
            ));
        }
        desktop::submit_file_dialog(window, process)?;
    }
    merge(
        &mut node,
        json!({"windowHandle":desktop::hex(window),
        "occurrenceIndex":if explicit {args.selector.occurrence_index}else{0},
        "pathLength":length,"verified":true,"submitted":submit}),
    );
    Ok(node)
}

fn merge(node: &mut Value, fields: Value) {
    node.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
}

fn get<T: Interface>(element: &IUIAutomationElement, id: UIA_PATTERN_ID) -> ToolResult<T> {
    unsafe { element.GetCurrentPatternAs::<T>(id) }.map_err(|_| {
        ToolError::new(
            "UI_PATTERN_UNAVAILABLE",
            "The selected control does not support the required UI Automation pattern",
        )
    })
}

fn focused(element: &IUIAutomationElement) -> bool {
    unsafe { element.CurrentHasKeyboardFocus() }.is_ok_and(|value| value.as_bool())
}

fn password(element: &IUIAutomationElement) -> bool {
    unsafe { element.CurrentIsPassword() }.map_or(true, |value| value.as_bool())
}

fn selected(element: &IUIAutomationElement) -> Option<bool> {
    let item: IUIAutomationSelectionItemPattern = get(element, UIA_SelectionItemPatternId).ok()?;
    unsafe { item.CurrentIsSelected() }
        .ok()
        .map(|x| x.as_bool())
}

fn toggle_state(element: &IUIAutomationElement) -> Option<ToggleState> {
    let button: IUIAutomationTogglePattern = get(element, UIA_TogglePatternId).ok()?;
    unsafe { button.CurrentToggleState() }.ok()
}

fn expanded_state(element: &IUIAutomationElement) -> Option<ExpandCollapseState> {
    let control: IUIAutomationExpandCollapsePattern =
        get(element, UIA_ExpandCollapsePatternId).ok()?;
    unsafe { control.CurrentExpandCollapseState() }.ok()
}

fn toggle_name(state: ToggleState) -> &'static str {
    match state {
        OFF => "off",
        ON => "on",
        INDETERMINATE => "indeterminate",
        _ => "unknown",
    }
}

fn expand_name(state: ExpandCollapseState) -> &'static str {
    match state {
        COLLAPSED => "collapsed",
        EXPANDED => "expanded",
        PARTIAL => "partially-expanded",
        LEAF => "leaf-node",
        _ => "unknown",
    }
}

fn toggle(element: &IUIAutomationElement, action: &str) -> ToolResult {
    let desired = match action {
        "on" => Some(ToggleState_On),
        "off" => Some(ToggleState_Off),
        "toggle" => None,
        _ => return Err(ToolError::invalid("action must be on, off, or toggle")),
    };
    let pattern: IUIAutomationTogglePattern = get(element, UIA_TogglePatternId)?;
    let before = unsafe { pattern.CurrentToggleState() }.map_err(failed)?;
    let mut after = before;
    for _ in 0..3 {
        if desired == Some(after) {
            break;
        }
        unsafe { pattern.Toggle() }.map_err(failed)?;
        after = unsafe { pattern.CurrentToggleState() }.map_err(failed)?;
        if desired.is_none() || after == before {
            break;
        }
    }
    Ok(
        json!({"action":action,"toggleMethod":"TogglePattern","stateBefore":toggle_name(before),
        "stateAfter":toggle_name(after),"verified":desired.map_or(after!=before, |target| target==after),"scrolledIntoView":false}),
    )
}

fn expand(element: &IUIAutomationElement, action: &str) -> ToolResult {
    let pattern: IUIAutomationExpandCollapsePattern = get(element, UIA_ExpandCollapsePatternId)?;
    let before = unsafe { pattern.CurrentExpandCollapseState() }.map_err(failed)?;
    let expanding = match action {
        "expand" => true,
        "collapse" => false,
        "toggle" => before == ExpandCollapseState_Collapsed,
        _ => {
            return Err(ToolError::invalid(
                "action must be expand, collapse, or toggle",
            ));
        }
    };
    let target = if expanding {
        ExpandCollapseState_Expanded
    } else {
        ExpandCollapseState_Collapsed
    };
    if before != target {
        if expanding {
            unsafe { pattern.Expand() }.map_err(failed)?;
        } else {
            unsafe { pattern.Collapse() }.map_err(failed)?;
        }
    }
    let after = unsafe { pattern.CurrentExpandCollapseState() }.map_err(failed)?;
    Ok(
        json!({"action":action,"expandCollapseMethod":"ExpandCollapsePattern","stateBefore":expand_name(before),
        "stateAfter":expand_name(after),"verified":after==target,"scrolledIntoView":false}),
    )
}

fn change_selection(element: &IUIAutomationElement, action: &str) -> ToolResult {
    let item: IUIAutomationSelectionItemPattern = get(element, UIA_SelectionItemPatternId)?;
    let before = unsafe { item.CurrentIsSelected() }
        .map_err(failed)?
        .as_bool();
    unsafe {
        match action {
            "select" => item.Select(),
            "add" => item.AddToSelection(),
            "remove" => item.RemoveFromSelection(),
            _ => return Err(ToolError::invalid("action must be select, add, or remove")),
        }
    }
    .map_err(failed)?;
    let after = unsafe { item.CurrentIsSelected() }
        .map_err(failed)?
        .as_bool();
    Ok(
        json!({"action":action,"selectionMethod":"SelectionItemPattern",
        "selectedBefore":before,"selectedAfter":after,"verified":after==(action!="remove"),"scrolledIntoView":false}),
    )
}

fn value_fields(element: &IUIAutomationElement, limit: usize) -> Value {
    let secret = password(element);
    let value = if secret { None } else { current_value(element) };
    let output = value.as_deref().map(|value| utf16_prefix(value, limit));
    json!({"isPassword":secret,"valueSupported":value.is_some(),"value":output,
        "valueTruncated":value.as_deref().zip(output).is_some_and(|(full,shown)| full.len()>shown.len())})
}

fn current_value(element: &IUIAutomationElement) -> Option<String> {
    if let Ok(pattern) = get::<IUIAutomationValuePattern>(element, UIA_ValuePatternId) {
        unsafe { pattern.CurrentValue() }
            .ok()
            .map(|value| value.to_string())
    } else if let Ok(pattern) =
        get::<IUIAutomationRangeValuePattern>(element, UIA_RangeValuePatternId)
    {
        unsafe { pattern.CurrentValue() }
            .ok()
            .map(|value| value.to_string())
    } else {
        let legacy: IUIAutomationLegacyIAccessiblePattern =
            get(element, UIA_LegacyIAccessiblePatternId).ok()?;
        unsafe { legacy.CurrentValue() }
            .ok()
            .map(|value| value.to_string())
    }
}

fn stable_value<T>(
    mut read: impl FnMut() -> ToolResult<T>,
    matches: impl Fn(&T) -> bool,
    failure_code: &'static str,
) -> ToolResult<T> {
    let mut consecutive = 0;
    let start = Instant::now();
    loop {
        let current = read()?;
        consecutive = if matches(&current) {
            consecutive + 1
        } else {
            0
        };
        if consecutive >= 3 {
            return Ok(current);
        }
        if start.elapsed() >= Duration::from_millis(600) {
            return Err(ToolError::new(
                failure_code,
                "The control did not settle at the requested value after the single write",
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn set_value(
    element: &IUIAutomationElement,
    input: &Value,
    window: HWND,
    set_focus: bool,
) -> ToolResult {
    if password(element) {
        return Err(ToolError::new(
            "ACCESS_DENIED",
            "Password controls require manual input",
        ));
    }
    let value = input["value"]
        .as_str()
        .ok_or_else(|| ToolError::invalid("value must be a string"))?;
    let text_pattern = get::<IUIAutomationValuePattern>(element, UIA_ValuePatternId);
    let slider = unsafe { element.CurrentControlType() }
        .is_ok_and(|control| control == UIA_SliderControlTypeId);
    if (slider || text_pattern.is_err())
        && let Ok(pattern) = get::<IUIAutomationRangeValuePattern>(element, UIA_RangeValuePatternId)
    {
        if input["append"] == true {
            return Err(ToolError::invalid(
                "A numeric range value cannot be appended",
            ));
        }
        let desired = value
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .ok_or_else(|| {
                ToolError::invalid("A numeric range control requires a finite number")
            })?;
        focus_value_control(element, window, set_focus)?;
        let result = range_with_pattern(&pattern, "set", &json!({"value":desired}))?;
        let readback = result["valueAfter"].to_string();
        return Ok(
            json!({"writeMethod":"RangeValuePattern","isPassword":false,"appended":false,
            "verified":true,"valueLength":readback.len(),"value":readback,"valueTruncated":false}),
        );
    }
    let pattern = text_pattern?;
    if unsafe { pattern.CurrentIsReadOnly() }
        .map_err(failed)?
        .as_bool()
    {
        return Err(ToolError::new(
            "UI_CONTROL_READ_ONLY",
            "The selected control is read-only",
        ));
    }
    let append = input["append"] == true;
    let mut target = if append {
        unsafe { pattern.CurrentValue() }
            .map_err(failed)?
            .to_string()
    } else {
        String::new()
    };
    target.push_str(value);
    let length = target.encode_utf16().count();
    if length > 65_536 || target.contains('\0') {
        return Err(ToolError::invalid(
            "The value contains NUL or exceeds 65536 characters",
        ));
    }
    focus_value_control(element, window, set_focus)?;
    unsafe { pattern.SetValue(&BSTR::from(&target)) }.map_err(failed)?;
    let readback = stable_value(
        || {
            unsafe { pattern.CurrentValue() }
                .map(|value| value.to_string())
                .map_err(failed)
        },
        |value| value == &target,
        "UI_VALUE_VERIFICATION_FAILED",
    )?;
    Ok(
        json!({"writeMethod":"ValuePattern","isPassword":false,"appended":append,"verified":true,
        "valueLength":readback.encode_utf16().count(),"value":utf16_prefix(&readback, 65_536),
        "valueTruncated":readback.encode_utf16().count()>65_536}),
    )
}

fn focus_value_control(
    element: &IUIAutomationElement,
    window: HWND,
    set_focus: bool,
) -> ToolResult<()> {
    if set_focus {
        unsafe { element.SetFocus() }.map_err(failed)?;
        desktop::require_foreground(window)?;
    }
    desktop::shell::require_input_desktop(&[window])?;
    verify_target(element, window)
}

fn read_text(element: &IUIAutomationElement, input: &Value) -> ToolResult {
    let scope = input["scope"].as_str().unwrap_or("document");
    if !matches!(scope, "document" | "visible" | "selection") {
        return Err(ToolError::invalid(
            "scope must be document, visible, or selection",
        ));
    }
    let start = integer(input, "startLine", 0, 0, 1_000_000)?;
    let lines = integer(input, "lineCount", 200, 1, 10_000)?;
    let cap = integer(input, "maxCharacters", 65_536, 1, 65_536)?;
    let is_password = password(element);
    if is_password {
        return Ok(
            json!({"scope":scope,"text":null,"characterCount":0,"characterCountExact":false,
            "returnedCharacters":0,"startLine":start,"requestedLineCount":lines,"returnedLineCount":0,
            "selectionCount":0,"isPassword":true,"redacted":true,"patternsUsed":[],"truncated":false}),
        );
    }
    const SCAN_LIMIT: i32 = 512 * 1024;
    let mut selection_count = 0;
    let (raw, source) =
        if let Ok(pattern) = get::<IUIAutomationTextPattern>(element, UIA_TextPatternId) {
            let text = if scope == "document" {
                let range = unsafe { pattern.DocumentRange() }.map_err(failed)?;
                unsafe { range.GetText(SCAN_LIMIT) }
                    .map_err(failed)?
                    .to_string()
            } else {
                let ranges = unsafe {
                    if scope == "visible" {
                        pattern.GetVisibleRanges()
                    } else {
                        pattern.GetSelection()
                    }
                }
                .map_err(failed)?;
                let count = unsafe { ranges.Length() }.map_err(failed)?;
                if scope == "selection" {
                    selection_count = count;
                }
                let mut text = String::new();
                for index in 0..count.min(100) {
                    let room = SCAN_LIMIT - text.encode_utf16().count() as i32;
                    if room <= 1 {
                        break;
                    }
                    let range = unsafe { ranges.GetElement(index) }.map_err(failed)?;
                    if index > 0 {
                        text.push('\n');
                    }
                    text.push_str(
                        &unsafe { range.GetText(room - 1) }
                            .map_err(failed)?
                            .to_string(),
                    );
                }
                text
            };
            (text, "TextPattern")
        } else if scope == "document" {
            let value = current_value(element).unwrap_or_else(|| {
                unsafe { element.CurrentName() }
                    .map(|name| name.to_string())
                    .unwrap_or_default()
            });
            (value, "ValueOrName")
        } else {
            return Err(ToolError::new(
                "UI_PATTERN_UNAVAILABLE",
                "This control cannot read visible or selected ranges",
            ));
        };
    let count = raw.encode_utf16().count();
    let all_lines = raw.lines().count();
    let selected: Vec<_> = raw
        .lines()
        .skip(start as usize)
        .take(lines as usize)
        .collect();
    let slice = selected.join("\n");
    let text = utf16_prefix(&slice, cap as usize);
    Ok(
        json!({"scope":scope,"text":text,"characterCount":count,"characterCountExact":count<(SCAN_LIMIT as usize),
        "returnedCharacters":text.encode_utf16().count(),"startLine":start,"requestedLineCount":lines,
        "returnedLineCount":text.lines().count(),"selectionCount":selection_count,
        "isReadOnly":get::<IUIAutomationValuePattern>(element, UIA_ValuePatternId).ok()
            .and_then(|provider| unsafe { provider.CurrentIsReadOnly() }.ok()).map(|x| x.as_bool()),
        "isPassword":false,"redacted":false,"caretPosition":null,"caretPositionExact":false,
        "patternsUsed":[source],"truncated":count>=SCAN_LIMIT as usize || text.len()<slice.len()
            || start as usize + selected.len() < all_lines}),
    )
}

fn range(element: &IUIAutomationElement, action: &str, input: &Value) -> ToolResult {
    let pattern: IUIAutomationRangeValuePattern = get(element, UIA_RangeValuePatternId)?;
    range_with_pattern(&pattern, action, input)
}

fn range_with_pattern(
    pattern: &IUIAutomationRangeValuePattern,
    action: &str,
    input: &Value,
) -> ToolResult {
    let minimum = unsafe { pattern.CurrentMinimum() }.map_err(failed)?;
    let maximum = unsafe { pattern.CurrentMaximum() }.map_err(failed)?;
    let before = unsafe { pattern.CurrentValue() }.map_err(failed)?;
    let readonly = unsafe { pattern.CurrentIsReadOnly() }
        .map_err(failed)?
        .as_bool();
    let small = unsafe { pattern.CurrentSmallChange() }.map_err(failed)?;
    let large = unsafe { pattern.CurrentLargeChange() }.map_err(failed)?;
    if ![minimum, maximum, before, small, large]
        .iter()
        .all(|value| value.is_finite())
        || minimum > maximum
    {
        return Err(ToolError::new(
            "UI_AUTOMATION_FAILED",
            "The control returned an invalid range",
        ));
    }
    let desired = match action {
        "get" => before,
        "set" => input["value"]
            .as_f64()
            .filter(|x| x.is_finite() && *x >= minimum && *x <= maximum)
            .ok_or_else(|| ToolError::invalid("value must be within the reported range"))?,
        "increase" => (before + small).min(maximum),
        "decrease" => (before - small).max(minimum),
        _ => {
            return Err(ToolError::invalid(
                "action must be get, set, increase, or decrease",
            ));
        }
    };
    if action != "get" {
        if readonly {
            return Err(ToolError::new(
                "UI_CONTROL_READ_ONLY",
                "The range is read-only",
            ));
        }
        if (before - desired).abs() > 1e-8 {
            unsafe { pattern.SetValue(desired) }.map_err(failed)?;
        }
    }
    let after = if action == "get" {
        before
    } else {
        stable_value(
            || unsafe { pattern.CurrentValue() }.map_err(failed),
            |current| (*current - desired).abs() <= 1e-8,
            "UI_RANGE_VALUE_VERIFICATION_FAILED",
        )?
    };
    Ok(
        json!({"action":action,"method":"RangeValuePattern","valueBefore":before,"valueAfter":after,
        "minimum":minimum,"maximum":maximum,"smallChange":small,"largeChange":large,"isReadOnly":readonly,
        "verified":true,"scrolledIntoView":false}),
    )
}

fn scroll(element: &IUIAutomationElement, input: &Value) -> ToolResult {
    let pattern: IUIAutomationScrollPattern = get(element, UIA_ScrollPatternId)?;
    let direction = input["direction"].as_str().unwrap_or_default();
    let amount = input["amount"].as_str().unwrap_or("page");
    let (horizontal, forward) = match direction {
        "up" => (false, false),
        "down" => (false, true),
        "left" => (true, false),
        "right" => (true, true),
        _ => {
            return Err(ToolError::invalid(
                "direction must be up, down, left, or right",
            ));
        }
    };
    let h_scroll = unsafe { pattern.CurrentHorizontallyScrollable() }
        .map_err(failed)?
        .as_bool();
    let v_scroll = unsafe { pattern.CurrentVerticallyScrollable() }
        .map_err(failed)?
        .as_bool();
    if (horizontal && !h_scroll) || (!horizontal && !v_scroll) {
        return Err(ToolError::new(
            "UI_SCROLL_NOT_SUPPORTED",
            "The control cannot scroll in that direction",
        ));
    }
    let old_h = unsafe { pattern.CurrentHorizontalScrollPercent() }.ok();
    let old_v = unsafe { pattern.CurrentVerticalScrollPercent() }.ok();
    if amount == "end" {
        let endpoint = if forward { 100.0 } else { 0.0 };
        let (h, v) = if horizontal {
            (endpoint, UIA_ScrollPatternNoScroll)
        } else {
            (UIA_ScrollPatternNoScroll, endpoint)
        };
        unsafe { pattern.SetScrollPercent(h, v) }.map_err(failed)?;
    } else {
        let delta = match (amount, forward) {
            ("small", false) => ScrollAmount_SmallDecrement,
            ("small", true) => ScrollAmount_SmallIncrement,
            ("page", false) => ScrollAmount_LargeDecrement,
            ("page", true) => ScrollAmount_LargeIncrement,
            _ => return Err(ToolError::invalid("amount must be small, page, or end")),
        };
        let (h, v) = if horizontal {
            (delta, ScrollAmount_NoAmount)
        } else {
            (ScrollAmount_NoAmount, delta)
        };
        unsafe { pattern.Scroll(h, v) }.map_err(failed)?;
    }
    let new_h = unsafe { pattern.CurrentHorizontalScrollPercent() }.ok();
    let new_v = unsafe { pattern.CurrentVerticalScrollPercent() }.ok();
    Ok(
        json!({"direction":direction,"amount":amount,"scrollMethod":"ScrollPattern",
        "horizontalScrollable":h_scroll,"verticalScrollable":v_scroll,"horizontalPercentBefore":old_h,
        "horizontalPercentAfter":new_h,"verticalPercentBefore":old_v,"verticalPercentAfter":new_v,
        "horizontalViewSize":unsafe { pattern.CurrentHorizontalViewSize() }.ok(),
        "verticalViewSize":unsafe { pattern.CurrentVerticalViewSize() }.ok(),"changed":old_h!=new_h || old_v!=new_v}),
    )
}

fn wait(
    automation: &IUIAutomation,
    window: HWND,
    selector: &Selector,
    input: &Value,
) -> ToolResult {
    let condition = match input["condition"].as_str().unwrap_or("exists") {
        "appears" => "exists",
        "disappears" => "not-exists",
        condition => condition,
    };
    if !matches!(
        condition,
        "exists"
            | "not-exists"
            | "enabled"
            | "disabled"
            | "focused"
            | "value-equals"
            | "value-contains"
            | "value-changed"
    ) {
        return Err(ToolError::invalid("Unsupported wait condition"));
    }
    let expected = input["expectedValue"].as_str();
    if matches!(condition, "value-equals" | "value-contains") && expected.is_none() {
        return Err(ToolError::invalid("expectedValue is required"));
    }
    let duration = integer(input, "timeoutMs", 10_000, 1, 300_000)?;
    let interval = integer(input, "pollIntervalMs", 200, 25, 5000)?;
    let start = Instant::now();
    let deadline = start + Duration::from_millis(duration as u64);
    let mut initial_value: Option<String> = None;
    let identity = desktop::pid(window);
    for poll in 1.. {
        desktop::guard_pid(window, Some(identity))?;
        let root = unsafe { automation.ElementFromHandle(window) }.map_err(failed)?;
        let result = select_checked(
            automation,
            &root,
            selector,
            input["strictWait"] == true && condition == "not-exists",
        );
        let mut observed = match result {
            Ok((element, mut node)) => {
                verify_target(&element, window)?;
                node["focused"] = json!(focused(&element));
                if condition.starts_with("value-") {
                    merge(&mut node, value_fields(&element, 65_536));
                }
                node["elementFound"] = json!(true);
                node
            }
            Err(error) if error.code() == "UI_ELEMENT_NOT_FOUND" => json!({"elementFound":false}),
            Err(error) => return Err(error),
        };
        let found = observed["elementFound"] == true;
        let value = observed["value"].as_str();
        let matches = match condition {
            "exists" => found,
            "not-exists" => !found,
            "enabled" => found && observed["enabled"] == true,
            "disabled" => found && observed["enabled"] == false,
            "focused" => found && observed["focused"] == true,
            "value-equals" => value.is_some() && value == expected,
            "value-contains" => value.is_some_and(|value| value.contains(expected.unwrap())),
            "value-changed" => value
                .zip(initial_value.as_deref())
                .is_some_and(|(value, initial)| value != initial),
            _ => unreachable!(),
        };
        if condition == "value-changed" && initial_value.is_none() {
            initial_value = value.map(str::to_owned);
        }
        if matches {
            let elapsed = start.elapsed().as_millis();
            merge(
                &mut observed,
                json!({"windowHandle":desktop::hex(window),"condition":condition,
                "completionReason":"condition-satisfied","finalState":condition,"expectedValue":expected,
                "initialValue":initial_value,"elapsedMs":elapsed,"waitedMs":elapsed,
                "pollCount":poll,"occurrenceIndex":selector.occurrence_index}),
            );
            return Ok(observed);
        }
        if Instant::now() >= deadline {
            return Err(ToolError::new(
                "UI_WAIT_TIMEOUT",
                format!(
                    "Condition '{condition}' was not satisfied within {duration} ms after {poll} polls"
                ),
            ));
        }
        std::thread::sleep(
            Duration::from_millis(interval as u64)
                .min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    unreachable!()
}

fn grid_read(element: &IUIAutomationElement, window: HWND, input: &Value) -> ToolResult {
    let grid: IUIAutomationGridPattern = get(element, UIA_GridPatternId)?;
    let rows = unsafe { grid.CurrentRowCount() }.map_err(failed)?;
    let columns = unsafe { grid.CurrentColumnCount() }.map_err(failed)?;
    let row_start = integer(input, "rowStart", 0, 0, i32::MAX)?;
    let column_start = integer(input, "columnStart", 0, 0, i32::MAX)?;
    let row_count = integer(input, "rowCount", 50, 1, 1000)?;
    let column_count = integer(input, "columnCount", 20, 1, 1000)?;
    let max_cells = integer(input, "maxCells", 1000, 1, 1000)? as usize;
    let last_row = row_start.saturating_add(row_count).min(rows);
    let last_column = column_start.saturating_add(column_count).min(columns);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut cells = Vec::new();
    let mut unavailable = 0;
    let mut returned_rows = 0;
    let mut returned_columns = 0;
    'rows: for row in row_start..last_row {
        for column in column_start..last_column {
            if cells.len() >= max_cells || Instant::now() > deadline {
                break 'rows;
            }
            match unsafe { grid.GetItem(row, column) } {
                Ok(item) if verify_target(&item, window).is_ok() => {
                    let (rs, cs) = spans(&item);
                    let mut cell = describe(&item);
                    merge(&mut cell, value_fields(&item, 1024));
                    merge(
                        &mut cell,
                        json!({"row":row,"column":column,"rowSpan":rs,"columnSpan":cs,
                        "selected":selected(&item),"available":true,"realized":false}),
                    );
                    cells.push(cell);
                }
                _ => {
                    unavailable += 1;
                    cells.push(json!({"row":row,"column":column,"name":"","automationId":"","controlType":"",
                        "available":false,"realized":false}));
                }
            }
            returned_rows = row - row_start + 1;
            returned_columns = returned_columns.max(column - column_start + 1);
        }
    }
    let table = get::<IUIAutomationTablePattern>(element, UIA_TablePatternId).ok();
    let row_headers = table
        .as_ref()
        .and_then(|table| unsafe { table.GetCurrentRowHeaders() }.ok());
    let column_headers = table
        .as_ref()
        .and_then(|table| unsafe { table.GetCurrentColumnHeaders() }.ok());
    let headers = |values: Option<IUIAutomationElementArray>| -> Vec<String> {
        let Some(values) = values else {
            return Vec::new();
        };
        let count = unsafe { values.Length() }.unwrap_or_default();
        (0..count.min(1000))
            .filter_map(|index| unsafe { values.GetElement(index) }.ok())
            .filter(|item| verify_target(item, window).is_ok() && !password(item))
            .filter_map(|item| unsafe { item.CurrentName() }.ok())
            .map(|name| utf16_prefix(&name.to_string(), 1024).to_owned())
            .collect()
    };
    Ok(
        json!({"rowCount":rows,"columnCount":columns,"rowStart":row_start,"requestedRowCount":row_count,
        "columnStart":column_start,"requestedColumnCount":column_count,"returnedRows":returned_rows,
        "returnedColumns":returned_columns,"cellCount":cells.len(),"unavailableCellCount":unavailable,
        "rowHeaders":headers(row_headers),"columnHeaders":headers(column_headers),"cells":cells,
        "patternsUsed":if table.is_some(){vec!["GridPattern","TablePattern"]}else{vec!["GridPattern"]},
        "truncated":cells.len()<((last_row-row_start).max(0) as usize)*((last_column-column_start).max(0) as usize)}),
    )
}

fn grid_select(
    element: &IUIAutomationElement,
    window: HWND,
    grid_node: Value,
    input: &Value,
    action: &str,
    set_focus: bool,
) -> ToolResult {
    let grid: IUIAutomationGridPattern = get(element, UIA_GridPatternId)?;
    let row = integer(input, "row", 0, 0, i32::MAX)?;
    let column = integer(input, "column", 0, 0, i32::MAX)?;
    let item = unsafe { grid.GetItem(row, column) }.map_err(failed)?;
    verify_target(&item, window)?;
    let realized = get::<IUIAutomationVirtualizedItemPattern>(&item, UIA_VirtualizedItemPatternId)
        .is_ok_and(|pattern| unsafe { pattern.Realize() }.is_ok());
    verify_target(&item, window)?;
    let scrolled = get::<IUIAutomationScrollItemPattern>(&item, UIA_ScrollItemPatternId)
        .is_ok_and(|pattern| unsafe { pattern.ScrollIntoView() }.is_ok());
    if set_focus {
        let _ = unsafe { item.SetFocus() };
    }
    let mut node = describe(&item);
    merge(&mut node, value_fields(&item, 1024));
    let (rs, cs) = spans(&item);
    let selection = if action == "activate" {
        let invoke: IUIAutomationInvokePattern = get(&item, UIA_InvokePatternId)?;
        let before = selected(&item);
        unsafe { invoke.Invoke() }.map_err(failed)?;
        json!({"selectedBefore":before,"selectedAfter":selected(&item),"verified":true,"method":"InvokePattern"})
    } else {
        let mut state = change_selection(&item, action)?;
        state["method"] = json!("SelectionItemPattern");
        state
    };
    let method = selection["method"].clone();
    merge(&mut node, selection);
    merge(
        &mut node,
        json!({"windowHandle":grid_node["windowHandle"],"processId":grid_node["processId"],
        "gridName":grid_node["name"],"gridAutomationId":grid_node["automationId"],
        "gridControlType":grid_node["controlType"],"gridOccurrenceIndex":grid_node["occurrenceIndex"],
        "row":row,"column":column,"rowSpan":rs,"columnSpan":cs,"action":action,
        "realized":realized,"scrolledIntoView":scrolled,"patternsUsed":["GridPattern",method]}),
    );
    Ok(node)
}

fn spans(item: &IUIAutomationElement) -> (i32, i32) {
    get::<IUIAutomationGridItemPattern>(item, UIA_GridItemPatternId)
        .ok()
        .map(|item| unsafe {
            (
                item.CurrentRowSpan().unwrap_or(1),
                item.CurrentColumnSpan().unwrap_or(1),
            )
        })
        .unwrap_or((1, 1))
}

fn integer(input: &Value, name: &str, default: i32, min: i32, max: i32) -> ToolResult<i32> {
    let value = match input.get(name) {
        Some(value) => value
            .as_i64()
            .and_then(|value| i32::try_from(value).ok())
            .ok_or_else(|| ToolError::invalid(format!("{name} must be a bounded integer")))?,
        None => default,
    };
    within(value, min, max, name)
}

fn utf16_prefix(text: &str, max: usize) -> &str {
    let mut used = 0;
    for (index, ch) in text.char_indices() {
        used += ch.len_utf16();
        if used > max {
            return &text[..index];
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use windows::{Win32::UI::WindowsAndMessaging::*, core::w};

    #[test]
    fn value_verification_requires_consecutive_matching_reads() {
        let mut reads = [25, 1, 25, 25, 25].into_iter();
        assert_eq!(
            stable_value(|| Ok(reads.next().unwrap()), |value| *value == 25, "TEST").unwrap(),
            25
        );
        assert!(reads.next().is_none());
        let mut reads = [25, 1].into_iter();
        let error = stable_value(
            || Ok(reads.next().unwrap_or(1)),
            |value| *value == 25,
            "UI_VALUE_VERIFICATION_FAILED",
        )
        .unwrap_err();
        assert_eq!(error.code(), "UI_VALUE_VERIFICATION_FAILED");
    }

    #[test]
    fn native_edit_control_can_be_read_and_updated_without_focusing_other_windows() {
        if std::env::var("AGENTBRIDGE_TEST_DIRECT_DESKTOP").as_deref() != Ok("1") {
            return;
        }
        let (handle_tx, handle_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let fixture = std::thread::spawn(move || unsafe {
            use windows::Win32::UI::Controls::{
                ICC_BAR_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx,
            };
            assert!(
                InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                    dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
                    dwICC: ICC_BAR_CLASSES,
                })
                .as_bool()
            );
            let window = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("AgentBridge UI Automation test fixture"),
                WS_POPUP | WS_VISIBLE,
                -30_000,
                -30_000,
                300,
                120,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let child = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                w!("initial"),
                WS_CHILD | WS_VISIBLE | WS_BORDER,
                10,
                10,
                200,
                30,
                Some(window),
                Some(HMENU(31usize as *mut std::ffi::c_void)),
                None,
                None,
            );
            let button = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Bridge fixture"),
                WS_CHILD | WS_VISIBLE,
                10,
                80,
                130,
                28,
                Some(window),
                Some(HMENU(33usize as *mut std::ffi::c_void)),
                None,
                None,
            )
            .unwrap();
            assert!(!button.is_invalid());
            let slider = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("msctls_trackbar32"),
                w!("AgentBridge slider"),
                WS_CHILD | WS_VISIBLE,
                10,
                48,
                230,
                30,
                Some(window),
                Some(HMENU(32usize as *mut std::ffi::c_void)),
                None,
                None,
            )
            .unwrap();
            if child.is_ok() {
                let _ = handle_tx.send((desktop::hex(window), desktop::hex(slider)));
                let mut message = MSG::default();
                while matches!(stop_rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                    while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            let _ = DestroyWindow(window);
            child.unwrap();
        });
        let (window, slider) = handle_rx.recv_timeout(Duration::from_secs(4)).unwrap();
        let agent = std::sync::Arc::new(crate::tools::Agent::new(
            crate::files::Workspaces::new(vec![]).unwrap(),
            true,
        ));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let call = |name: &str, args: Value| {
            let tool = crate::tools::TOOLS.iter().find(|t| t.name == name).unwrap();
            tool.validate_local(args.as_object().unwrap()).unwrap();
            rt.block_on(agent.execute(tool, args))
        };
        let pid = std::process::id();
        let target = json!({"windowHandle":window,"expectedProcessId":pid});
        let tree = call("ui_tree", target.clone()).unwrap();
        assert!(tree["nodeCount"].as_i64().unwrap() >= 4);
        let button = json!({"windowHandle":window,"expectedProcessId":pid,"controlType":"Button","name":"Bridge fixture"});
        let found = call("ui_find", button.clone()).unwrap();
        assert_eq!(found["found"], true);
        let mut click = button.clone();
        click["focusWindow"] = json!(false);
        assert!(call("ui_click", click).unwrap()["clickMethod"].is_string());
        let mut wrong = target.clone();
        wrong["expectedProcessId"] = json!(pid + 1);
        assert_eq!(
            call("ui_tree", wrong).unwrap_err().code(),
            "WINDOW_GUARD_MISMATCH"
        );
        #[cfg(feature = "dev-execution")]
        {
            let plan = json!({"steps":[{"id":"check","tool":"ui_tree","args":target,
                "wait":{"mode":"until","probe":{"tool":"ui_find","args":button},"pointer":"/found","equals":true}}]});
            let reply = rt.block_on(crate::execution::local(
                &agent,
                plan.as_object().unwrap().clone(),
                None,
            ));
            let v = reply.structured_content.unwrap();
            assert_eq!(v["steps"][0]["probes"], 1, "{v}");
        }
        let resize = json!({"windowHandle":window,"expectedProcessId":pid,"x":-29999,"y":-29999,"width":320,"height":130});
        let resized = call("window_resize", resize).unwrap();
        assert_eq!(resized["bounds"]["width"], 320, "{resized}");
        let mut args = json!({"windowHandle":window,"controlType":"Edit","focusWindow":false});
        let read = execute("UiGetValueCommand", args.clone());
        args["value"] = json!("đã sửa");
        let changed = call("ui_set_value", args.clone());
        args.as_object_mut().unwrap().remove("value");
        let state = execute("UiGetStateCommand", args);
        let dialog = execute(
            "FileDialogSetPathCommand",
            json!({"windowHandle":window,"controlType":"Edit",
            "path":"F:\\fixture\\tệp.txt","focusWindow":false}),
        );
        let numeric = execute(
            "UiSetValueCommand",
            json!({
                "windowHandle":window,"controlType":"Slider","value":"25","focusWindow":false
            }),
        );
        let native_position = unsafe {
            SendMessageW(
                desktop::handle(&slider).unwrap(),
                WM_USER, // TBM_GETPOS in the Windows SDK.
                None,
                None,
            )
        }
        .0;
        let _ = stop_tx.send(());
        fixture.join().unwrap();
        assert_eq!(read.unwrap()["value"], "initial");
        let changed = changed.unwrap();
        assert_eq!(changed["verified"], true);
        assert_eq!(changed["value"], "đã sửa");
        assert_eq!(state.unwrap()["enabled"], true);
        let dialog = dialog.unwrap();
        assert_eq!(dialog["verified"], true);
        assert_eq!(dialog["submitted"], false);
        let numeric = numeric.unwrap();
        assert_eq!(numeric["writeMethod"], "RangeValuePattern");
        assert_eq!(numeric["verified"], true);
        assert_eq!(native_position, 25);
    }
}
