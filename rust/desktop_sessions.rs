//! In-memory, opt-in undo journal. No screenshots, command arguments or UI text.
use super::*;
use std::{
    sync::{Arc, Mutex},
    thread,
    time::Instant,
};
use uia::session::Meta;
use uuid::Uuid;

pub(crate) fn tracked(name: &str) -> bool {
    matches!(
        name,
        "window_focus"
            | "mouse_move"
            | "screen_click"
            | "screen_double_click"
            | "screen_right_click"
            | "window_click"
            | "ui_click"
            | "ui_hotkey"
    )
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Window {
    raw: usize,
    thread: u32,
    pid: u32,
}
impl Window {
    fn hwnd(self) -> HWND {
        HWND(self.raw as _)
    }
    fn get(h: HWND) -> Option<Self> {
        let (thread, pid) = window_identity(h).ok()?;
        Some(Self {
            raw: h.0 as usize,
            thread,
            pid,
        })
    }
    fn active() -> Option<Self> {
        Self::get(unsafe { GetForegroundWindow() })
    }
    fn valid(self) -> bool {
        Self::get(self.hwnd()) == Some(self) && shell::require_input_desktop(&[self.hwnd()]).is_ok()
    }
    fn info(self) -> Value {
        json!({"windowHandle":hex(self.hwnd()),"processId":self.pid})
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Position {
    win: Window,
    point: [i32; 2],
    input: u32,
}
fn position() -> Option<Position> {
    let mut point = POINT::default();
    let mut input = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        GetCursorPos(&mut point).ok()?;
        GetLastInputInfo(&mut input).ok().ok()?;
    }
    Some(Position {
        win: Window::active()?,
        point: [point.x, point.y],
        input: input.dwTime,
    })
}
fn quiet() -> bool {
    ![
        VK_LBUTTON,
        VK_RBUTTON,
        VK_MBUTTON,
        VK_XBUTTON1,
        VK_XBUTTON2,
        VK_MENU,
        VK_SHIFT,
        VK_CONTROL,
        VK_LWIN,
        VK_RWIN,
        VK_ESCAPE,
    ]
    .iter()
    .any(|k| unsafe { GetAsyncKeyState(k.0 as i32) } < 0)
}
#[derive(Clone, PartialEq, Eq)]
struct View {
    ui: Option<Meta>,
    menu: Option<usize>,
    caption: String,
}
impl View {
    fn read(w: Window) -> Self {
        let mut gi = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let menu = unsafe { GetGUIThreadInfo(w.thread, &mut gi) }
            .ok()
            .map(|_| {
                if (gi.flags.0 & (GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE).0) != 0 {
                    (gi.hwndMenuOwner.0 as usize).max(1)
                } else {
                    0
                }
            });
        Self {
            ui: uia::session::snapshot(w.hwnd()),
            menu,
            caption: sha256(title(w.hwnd()).as_bytes()),
        }
    }
    fn popup_change(&self, after: &Self) -> bool {
        (self.menu == Some(0) && after.menu.is_some_and(|x| x != 0))
            || self
                .ui
                .as_ref()
                .zip(after.ui.as_ref())
                .is_some_and(|(a, b)| b.popups.iter().any(|p| !a.popups.contains(p)))
    }
    fn same_popups(&self, o: &Self) -> bool {
        self.menu == o.menu
            && self.ui.as_ref().map(|u| &u.popups) == o.ui.as_ref().map(|u| &u.popups)
    }
    fn same_tabs(&self, o: &Self) -> bool {
        self.ui.as_ref().map(|u| &u.tabs) == o.ui.as_ref().map(|u| &u.tabs)
    }
}
struct Step {
    before: Position,
    after: Position,
    target: Window,
    old: View,
    new: View,
}
struct Journal {
    id: Uuid,
    owner: holds::Owner,
    deadline: Instant,
    limit: usize,
    initial: Position,
    view: View,
    steps: Vec<Step>,
    timer: thread::Thread,
    interrupted: bool,
}
impl Drop for Journal {
    fn drop(&mut self) {
        self.timer.unpark();
    }
}
#[derive(Default, Clone)]
pub(crate) struct Sessions(Arc<Mutex<Option<Journal>>>);
const PARTS: [&str; 4] = ["popups", "tabs", "focus", "cursor"];
fn parts(args: &Value) -> ToolResult<Vec<&'static str>> {
    let mode = match args.get("restore") {
        None => Some("full"),
        Some(v) => v.as_str(),
    };
    match (mode, args.get("parts")) {
        (Some("full"), None) => Ok(PARTS.to_vec()),
        (Some("none"), None) => Ok(vec![]),
        (Some("partial"), Some(Value::Array(a))) if (1..=4).contains(&a.len()) => {
            let selected: Vec<_> = PARTS
                .into_iter()
                .filter(|p| a.iter().any(|v| v == p))
                .collect();
            if selected.len() != a.len() {
                return Err(ToolError::invalid("Unknown or duplicate part"));
            }
            Ok(selected)
        }
        _ => Err(ToolError::invalid(
            "Use full/none without parts or partial with unique nonempty parts",
        )),
    }
}
fn missing() -> ToolError {
    ToolError::new(
        "UI_SESSION_INVALID",
        "Unknown, expired or foreign UI session",
    )
}
fn number(v: &Value, k: &str, default: u64, min: u64, max: u64) -> ToolResult<u64> {
    match v.get(k) {
        None => Ok(default),
        Some(x) => x
            .as_u64()
            .filter(|i| (min..=max).contains(i))
            .ok_or_else(|| ToolError::invalid(format!("{k} must be {min}..{max}"))),
    }
}
impl Sessions {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Journal>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn shutdown(&self) {
        let mut slot = self.lock();
        if let Some(j) = slot.take() {
            j.finish(&PARTS);
        }
    }
    pub fn control(&self, name: &str, args: &Value, owner: &holds::Owner) -> ToolResult {
        let mut slot = self.lock();
        if name == "session_end" {
            let selected = parts(args)?;
            let j = slot.as_ref().ok_or_else(missing)?;
            j.check(&args["uiSession"], owner)?;
            let j = slot.take().unwrap();
            return Ok(j.finish(&selected));
        }
        if slot.is_some() {
            return Err(ToolError::new(
                "UI_SESSION_BUSY",
                "Finish the active UI session first",
            ));
        }
        let ms = number(args, "timeoutMs", 30000, 5000, 60000)?;
        let limit = number(args, "maxSteps", 32, 1, 64)? as usize;
        let initial = position()
            .filter(|p| p.win.valid())
            .ok_or_else(|| ToolError::new("NO_FOREGROUND", "No accessible foreground window"))?;
        let view = View::read(initial.win);
        if position() != Some(initial) || !owner.live() {
            return Err(ToolError::new(
                "UI_CHANGED",
                "Desktop changed during snapshot",
            ));
        }
        let id = Uuid::new_v4();
        let deadline = Instant::now() + Duration::from_millis(ms);
        let state = self.clone();
        let timer = thread::Builder::new()
            .name("ui-cleanup".into())
            .spawn(move || {
                loop {
                    thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
                    let mut s = state.lock();
                    if s.as_ref().is_none_or(|j| j.id != id) {
                        break;
                    }
                    if Instant::now() >= deadline {
                        if let Some(j) = s.take() {
                            j.finish(&PARTS);
                        }
                        break;
                    }
                }
            })
            .map_err(|_| ToolError::new("INTERNAL_ERROR", "Cannot start cleanup timer"))?;
        let reply = json!({"uiSession":id.to_string(),"timeoutMs":ms,"maxSteps":limit,"foreground":initial.win.info(),"cursor":initial.point,
        "nativeMenu":view.menu.map(|m|m!=0),"popupCount":view.ui.as_ref().map(|m|m.popups.len()),"selectedTabs":view.ui.as_ref().map(|m|m.tabs.len())});
        *slot = Some(Journal {
            id,
            owner: owner.clone(),
            initial,
            view,
            deadline,
            limit,
            steps: vec![],
            timer: timer.thread().clone(),
            interrupted: false,
        });
        Ok(reply)
    }
    pub fn around(
        &self,
        tag: Option<Value>,
        owner: &holds::Owner,
        name: &str,
        target: Option<HWND>,
        run: impl FnOnce() -> ToolResult,
    ) -> ToolResult {
        let Some(tag) = tag else { return run() };
        let mut slot = self.lock();
        let j = slot.as_mut().ok_or_else(missing)?;
        j.check(&tag, owner)?;
        if j.steps.len() >= j.limit {
            return Err(ToolError::new(
                "UI_STEP_LIMIT",
                "End session before more tracked actions",
            ));
        }
        let before = position().ok_or_else(missing)?;
        let expected = j.steps.last().map(|x| x.after).unwrap_or(j.initial);
        if expected != before || j.interrupted {
            j.interrupted = true;
            return Err(ToolError::new(
                "UI_CHANGED",
                "Desktop changed outside this session",
            ));
        }
        let target = target.and_then(Window::get).unwrap_or(before.win);
        if !target.valid() {
            return Err(missing());
        }
        let old = View::read(target);
        j.check(&tag, owner)?;
        if position() != Some(before) || !quiet() {
            return Err(ToolError::new("UI_CHANGED", "Desktop busy or changed"));
        }
        let result = run();
        // Allow Electron hover menus to materialize, but do not attribute
        // a concurrent user's input during the settle period to this action.
        let settled = position();
        thread::sleep(Duration::from_millis(if name == "mouse_move" {
            350
        } else {
            150
        }));
        let new = View::read(target);
        if let Some(after) = position() {
            if settled.is_some_and(|p| p.input != after.input || p.point != after.point)
                || (after.win != target && after.win != before.win)
            {
                j.interrupted = true
            }
            j.steps.push(Step {
                before,
                after,
                target,
                old,
                new,
            });
        } else {
            j.interrupted = true
        }
        result
    }
}
impl Journal {
    fn check(&self, id: &Value, owner: &holds::Owner) -> ToolResult<()> {
        if !owner.same(&self.owner)
            || !owner.live()
            || Instant::now() >= self.deadline
            || id.as_str().and_then(|s| Uuid::parse_str(s).ok()) != Some(self.id)
        {
            return Err(missing());
        }
        Ok(())
    }
    fn finish(&self, parts: &[&str]) -> Value {
        let count = self.steps.len();
        if parts.is_empty() {
            return json!({"steps":count,"restored":[],"skipped":[],"drift":[],"kept":true});
        }
        let mut skipped = vec![];
        let mut restored = vec![];
        let mut drift = vec![];
        let mut unverified = vec![];
        let reservation = holds::reserve_escape().ok();
        let mut expected = self.steps.last().map(|s| s.after).unwrap_or(self.initial);
        for s in self.steps.iter().rev() {
            if reservation.is_none()
                || self.interrupted
                || !quiet()
                || position() != Some(expected)
                || !expected.win.valid()
            {
                skipped.push("desktopChangedOrBusy");
                break;
            }
            if parts.contains(&"popups") && s.old.popup_change(&s.new) {
                let now = View::read(s.target);
                if !now.same_popups(&s.old) {
                    if s.target == expected.win && now == s.new && escape(s.target, expected) {
                        restored.push("popups");
                        thread::sleep(Duration::from_millis(160));
                        if let Some(p) = position() {
                            expected.input = p.input
                        }
                    } else {
                        skipped.push("popups")
                    }
                }
            }
            if parts.contains(&"tabs") && !s.old.same_tabs(&s.new) {
                let now = View::read(s.target);
                if !now.same_tabs(&s.old) {
                    let tab = s.old.ui.as_ref().zip(s.new.ui.as_ref()).and_then(|(a, b)| {
                        let mut diff = a.tabs.iter().filter(|id| !b.tabs.contains(id));
                        let id = diff.next()?;
                        (diff.next().is_none() && a.tabs.len() == b.tabs.len()).then_some(id)
                    });
                    if expected.win == s.target
                        && now.same_tabs(&s.new)
                        && now.same_popups(&s.old)
                        && position() == Some(expected)
                        && tab.is_some_and(|id| {
                            uia::session::select_tab(s.target.hwnd(), id, || {
                                position() == Some(expected) && quiet() && s.target.valid()
                            })
                        })
                    {
                        restored.push("tabs");
                    } else {
                        skipped.push("tabs")
                    }
                }
            }
            if parts.contains(&"focus")
                && s.before.win != s.after.win
                && expected.win != s.before.win
            {
                if expected.win == s.after.win
                    && s.before.win.valid()
                    && position() == Some(expected)
                    && quiet()
                    && focus(s.before.win.hwnd()).is_ok()
                {
                    expected.win = s.before.win;
                    restored.push("focus")
                } else {
                    skipped.push("focus")
                }
            }
            if parts.contains(&"cursor")
                && s.before.point != s.after.point
                && expected.point != s.before.point
            {
                if position() == Some(expected)
                    && quiet()
                    && unsafe { SetCursorPos(s.before.point[0], s.before.point[1]) }.is_ok()
                {
                    expected.point = s.before.point;
                    restored.push("cursor");
                    if let Some(p) = position() {
                        expected.input = p.input
                    }
                } else {
                    skipped.push("cursor")
                }
            }
        }
        let current = position();
        if current.map(|p| p.win) != Some(self.initial.win) {
            drift.push("focus")
        }
        if current.map(|p| p.point) != Some(self.initial.point) {
            drift.push("cursor")
        }
        let mut seen = vec![];
        for (w, base) in std::iter::once((self.initial.win, &self.view))
            .chain(self.steps.iter().map(|s| (s.target, &s.old)))
        {
            if seen.contains(&w) {
                continue;
            }
            seen.push(w);
            if !w.valid() {
                drift.push("windowGone");
                continue;
            }
            let now = View::read(w);
            if now.menu.is_none() || base.menu.is_none() {
                unverified.push("nativeMenu")
            }
            if now.ui.is_none() || base.ui.is_none() {
                unverified.push("uia")
            }
            if !now.same_popups(base) {
                drift.push("popups")
            }
            if !now.same_tabs(base) {
                drift.push("tabs")
            }
            if now.caption != base.caption {
                drift.push("titleOrConversation")
            }
        }
        for v in [&mut drift, &mut skipped, &mut unverified] {
            v.sort();
            v.dedup();
        }
        json!({"steps":count,"restored":restored,"skipped":skipped,"drift":drift,"unverified":unverified,"kept":false})
    }
}
fn escape(win: Window, p: Position) -> bool {
    if !win.valid() || position() != Some(p) || !quiet() || Window::active() != Some(win) {
        return false;
    }
    send_input(
        &[
            key_event(VK_ESCAPE.0, 0, KEYBD_EVENT_FLAGS(0)),
            key_event(VK_ESCAPE.0, 0, KEYEVENTF_KEYUP),
        ],
        "ESCAPE_FAILED",
    )
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        files::Workspaces,
        tools::{Agent, TOOLS},
    };
    async fn call(agent: &Arc<Agent>, name: &str, args: Value) -> ToolResult {
        let t = TOOLS.iter().find(|t| t.name == name).unwrap();
        t.validate_local(args.as_object().unwrap())?;
        agent.execute(t, args).await
    }
    #[test]
    fn modes_and_limits() {
        assert_eq!(parts(&json!({})).unwrap(), PARTS);
        assert!(parts(&json!({"restore":"none"})).unwrap().is_empty());
        assert_eq!(
            parts(&json!({"restore":"partial","parts":["cursor"]})).unwrap(),
            ["cursor"]
        );
        for v in [
            json!({"restore":"partial"}),
            json!({"parts":["cursor"]}),
            json!({"restore":"partial","parts":["tabs","tabs"]}),
            json!({"restore":"partial","parts":["unknown"]}),
        ] {
            assert!(parts(&v).is_err())
        }
        let s = Sessions::default();
        let input = holds::Session::default();
        for a in [
            json!({"timeoutMs":1}),
            json!({"maxSteps":65}),
            json!({"timeoutMs":60001}),
        ] {
            assert!(s.control("session_begin", &a, &input.owner()).is_err())
        }
        assert!(
            s.around(
                Some(json!("bogus")),
                &input.owner(),
                "ui_click",
                None,
                || panic!()
            )
            .is_err()
        );
    }
    #[tokio::test]
    async fn no_desktop_no_session() {
        let agent = Arc::new(Agent::new(Workspaces::new(vec![]).unwrap(), false));
        assert!(call(&agent, "session_begin", json!({})).await.is_err());
    }
    #[tokio::test]
    #[ignore = "Direct Windows test on an idle Antigravity conversation, explicit HWND and PID required"]
    async fn antigravity_menu_full() {
        run_menu("full").await
    }
    #[tokio::test]
    #[ignore = "Direct Windows test, explicit Antigravity HWND and PID required"]
    async fn antigravity_menu_none() {
        run_menu("none").await
    }
    #[tokio::test]
    #[ignore = "Direct Windows test, explicit Antigravity HWND and PID required"]
    async fn antigravity_menu_partial() {
        run_menu("partial").await
    }
    #[tokio::test]
    #[ignore = "Direct Windows test, explicit Antigravity HWND and PID required"]
    async fn antigravity_menu_timeout() {
        run_menu("timeout").await
    }
    async fn run_menu(mode: &str) {
        let hwnd = std::env::var("AB_TEST_AGY_HWND").unwrap();
        let pid = std::env::var("AB_TEST_AGY_PID")
            .unwrap()
            .parse::<u32>()
            .unwrap();
        let win = Window::get(handle(&hwnd).unwrap()).unwrap();
        assert_eq!(win.pid, pid);
        let agent = Arc::new(Agent::new(Workspaces::new(vec![]).unwrap(), true));
        let begin = call(
            &agent,
            "session_begin",
            json!({"maxSteps":3,"timeoutMs":if mode=="timeout"{9000}else{45000}}),
        )
        .await
        .unwrap();
        let id = &begin["uiSession"];
        let initial = agent.sessions.lock().as_ref().unwrap().initial;
        let guard = Cleanup(initial, win);
        assert!(call(&agent, "session_begin", json!({})).await.is_err());
        assert!(
            agent
                .sessions
                .control(
                    "session_end",
                    &json!({"uiSession":id,"restore":"none"}),
                    &holds::Session::default().owner()
                )
                .is_err()
        );
        call(
            &agent,
            "window_focus",
            json!({"windowHandle":hwnd,"uiSession":id,"autoScreenshot":"off"}),
        )
        .await
        .unwrap();
        assert_eq!(Window::active(), Some(win));
        let before = View::read(win);
        assert!(
            before.ui.as_ref().is_some_and(|m| m.popups.is_empty()),
            "Pre-existing menu or no UIA"
        );
        let (x, y) = uia::session::model_button(win.hwnd()).expect("No visible model button");
        let action = json!({"uiSession":id,"expectedForegroundWindowHandle":hwnd,"expectedProcessId":pid,"x":x,"y":y,"autoScreenshot":"off"});
        call(&agent, "mouse_move", action.clone()).await.unwrap();
        call(&agent, "screen_click", action).await.unwrap();
        thread::sleep(Duration::from_millis(180));
        let open = View::read(win);
        eprintln!(
            "menu observable={} view usage={}",
            before.popup_change(&open),
            uia::session::usage_visible(win.hwnd())
        );
        assert!(before.popup_change(&open), "Menu did not open");
        assert!(
            uia::session::usage_visible(win.hwnd()),
            "Missing View Usage"
        );
        assert!(
            agent
                .sessions
                .around(
                    Some(id.clone()),
                    &agent.input.owner(),
                    "mouse_move",
                    None,
                    || panic!("step limit bypassed")
                )
                .is_err()
        );
        if mode == "timeout" {
            // A disconnected client can no longer send session_end.
            agent.input.cancel();
            assert!(wait_until(Duration::from_secs(13), || agent
                .sessions
                .lock()
                .is_none()));
        } else {
            let mut end = json!({"uiSession":id,"restore":mode});
            if mode == "partial" {
                end["parts"] = json!(["popups"]);
            }
            let r = call(&agent, "session_end", end).await.unwrap();
            eprintln!("restore result {r}");
            assert_eq!(r["skipped"], json!([]));
            assert_eq!(r["kept"], mode == "none");
            if mode == "full" {
                assert_eq!(r["drift"], json!([]));
            }
            assert!(
                call(&agent, "session_end", json!({"uiSession":id}))
                    .await
                    .is_err()
            );
        }
        let after = View::read(win);
        if mode == "none" {
            assert!(open.same_popups(&after));
            assert!(uia::session::usage_visible(win.hwnd()));
        } else {
            assert!(before.same_popups(&after));
            assert!(!uia::session::usage_visible(win.hwnd()));
        }
        if mode == "none" || mode == "partial" {
            assert_eq!(Window::active(), Some(win));
            assert_eq!(position().unwrap().point, [x, y]);
        } else {
            assert_eq!(Window::active(), Some(initial.win));
            assert_eq!(position().unwrap().point, initial.point);
        }
        drop(guard);
    }
    struct Cleanup(Position, Window);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if Window::active() != Some(self.1) {
                return;
            }
            if uia::session::usage_visible(self.1.hwnd())
                && let Some(p) = position()
            {
                escape(self.1, p);
                thread::sleep(Duration::from_millis(200));
            }
            if self.0.win.valid() && self.1.valid() && Window::active() == Some(self.1) && quiet() {
                let _ = focus(self.0.win.hwnd());
                let _ = unsafe { SetCursorPos(self.0.point[0], self.0.point[1]) };
            }
        }
    }
}
