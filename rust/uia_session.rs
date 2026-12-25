//! Narrow UIA queries: never keep element handles, page text or editable values.
use super::*;
use windows::Win32::System::{Ole::*, Variant::VARIANT};

#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub(crate) struct Meta {
    pub popups: Vec<Vec<i32>>,
    pub tabs: Vec<Vec<i32>>,
}

fn runtime_id(e: &IUIAutomationElement) -> Option<Vec<i32>> {
    unsafe {
        let a = e.GetRuntimeId().ok()?;
        if a.is_null() {
            return None;
        }
        let result = (|| {
            if SafeArrayGetDim(a) != 1 || SafeArrayGetElemsize(a) != 4 {
                return None;
            }
            let lo = SafeArrayGetLBound(a, 1).ok()?;
            let hi = SafeArrayGetUBound(a, 1).ok()?;
            if !(0..32).contains(&hi.checked_sub(lo)?) {
                return None;
            }
            let mut id = Vec::new();
            for i in lo..=hi {
                let mut v = 0i32;
                SafeArrayGetElement(a, &i, (&mut v as *mut i32).cast()).ok()?;
                id.push(v);
            }
            Some(id)
        })();
        let _ = SafeArrayDestroy(a);
        result
    }
}

fn find(window: HWND, select: Option<&[i32]>, guard: impl Fn() -> bool) -> ToolResult<Meta> {
    let _com = Com::enter()?;
    let a = automation()?;
    let mut out = Meta::default();
    unsafe {
        let root = a.ElementFromHandle(window).map_err(failed)?;
        let kind = |c: UIA_CONTROLTYPE_ID| {
            a.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(c.0))
                .map_err(failed)
        };
        let mut filter = kind(UIA_TabItemControlTypeId)?;
        if select.is_none() {
            for t in [UIA_MenuControlTypeId, UIA_WindowControlTypeId] {
                filter = a.CreateOrCondition(&filter, &kind(t)?).map_err(failed)?;
            }
            let dialog = a
                .CreatePropertyCondition(UIA_IsDialogPropertyId, &VARIANT::from(true))
                .map_err(failed)?;
            filter = a.CreateOrCondition(&filter, &dialog).map_err(failed)?;
            for role in ["menu", "dialog", "listbox", "alertdialog"] {
                let r = a
                    .CreatePropertyCondition(UIA_AriaRolePropertyId, &VARIANT::from(role))
                    .map_err(failed)?;
                filter = a.CreateOrCondition(&filter, &r).map_err(failed)?;
            }
        }
        let items = root
            .FindAll(TreeScope_Descendants, &filter)
            .map_err(failed)?;
        let n = items.Length().map_err(failed)?;
        if n > 128 {
            return Err(ToolError::new("UI_LIMIT", "Too many UI elements"));
        }
        for i in 0..n {
            let e = items.GetElement(i).map_err(failed)?;
            let t = e.CurrentControlType().map_err(failed)?;
            if t == UIA_TabItemControlTypeId {
                let Ok(pattern) = e.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                ) else {
                    continue;
                };
                let Some(id) = runtime_id(&e) else { continue };
                if let Some(wanted) = select {
                    if wanted == id {
                        desktop::require_foreground(window)?;
                        if !guard() {
                            return Err(ToolError::new(
                                "UI_CHANGED",
                                "Desktop changed during tab lookup",
                            ));
                        }
                        pattern.Select().map_err(failed)?;
                        return Ok(out);
                    }
                } else if pattern.CurrentIsSelected().map_err(failed)?.as_bool() {
                    out.tabs.push(id)
                }
            } else if select.is_none() && !e.CurrentIsOffscreen().map_err(failed)?.as_bool() {
                let id = runtime_id(&e)
                    .ok_or_else(|| ToolError::new("UI_CHANGED", "Cannot verify popup identity"))?;
                out.popups.push(id);
            }
        }
    }
    if select.is_some() {
        return Err(ToolError::new(
            "TAB_GONE",
            "Original tab no longer available",
        ));
    }
    out.popups.sort();
    out.tabs.sort();
    Ok(out)
}
pub(crate) fn snapshot(window: HWND) -> Option<Meta> {
    find(window, None, || true).ok()
}
pub(crate) fn select_tab(window: HWND, id: &[i32], guard: impl Fn() -> bool) -> bool {
    find(window, Some(id), guard).is_ok()
}

#[cfg(test)]
pub(crate) fn model_button(window: HWND) -> Option<(i32, i32)> {
    let _com = Com::enter().ok()?;
    let a = automation().ok()?;
    unsafe {
        let root = a.ElementFromHandle(window).ok()?;
        let buttons = a
            .CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &VARIANT::from(UIA_ButtonControlTypeId.0),
            )
            .ok()?;
        let list = root.FindAll(TreeScope_Descendants, &buttons).ok()?;
        for i in (0..list.Length().ok()?).rev().take(100) {
            let e = list.GetElement(i).ok()?;
            if e.CurrentName()
                .ok()?
                .to_string()
                .starts_with("Select model, current:")
                && !e.CurrentIsOffscreen().ok()?.as_bool()
            {
                let r = e.CurrentBoundingRectangle().ok()?;
                return Some(((r.left + r.right) / 2, (r.top + r.bottom) / 2));
            }
        }
    }
    None
}
#[cfg(test)]
pub(crate) fn usage_visible(window: HWND) -> bool {
    usage_point(window).is_some()
}
#[cfg(test)]
pub(crate) fn usage_point(window: HWND) -> Option<(i32, i32)> {
    let _com = Com::enter().ok()?;
    let a = automation().ok()?;
    unsafe {
        let root = a.ElementFromHandle(window).ok()?;
        for label in ["View Usage", "View usage"] {
            let name = a
                .CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(label))
                .ok()?;
            if let Ok(e) = root.FindFirst(TreeScope_Descendants, &name)
                && !e.CurrentIsOffscreen().ok()?.as_bool()
            {
                let r = e.CurrentBoundingRectangle().ok()?;
                return Some(((r.left + r.right) / 2, (r.top + r.bottom) / 2));
            }
        }
    }
    None
}
