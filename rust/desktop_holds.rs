use super::*;
use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
};
use std::time::Instant;
use windows::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE, LRESULT},
    System::Threading::CreateMutexW,
};
use windows::core::w;

// Only the transport owns Session. Detached blocking tasks carry a generation
// so they cannot press a key after the connection has been closed.
#[derive(Default)]
pub(crate) struct Session(Arc<AtomicU64>);
#[derive(Clone)]
pub(crate) struct Owner(Arc<AtomicU64>, u64);
impl Session {
    pub fn owner(&self) -> Owner {
        Owner(self.0.clone(), self.0.load(SeqCst))
    }
    pub fn cancel(&self) {
        self.owner().cancel()
    }
    pub fn idle(&self) -> bool {
        Arc::strong_count(&self.0) == 1
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.cancel()
    }
}
// Tokio may drop a future while its blocking SendInput worker is still live.
pub struct Pending(pub Option<Owner>);
impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(owner) = self.0.take() {
            owner.cancel()
        }
    }
}

impl Owner {
    pub(super) fn live(&self) -> bool {
        self.0.load(SeqCst) == self.1
    }
    pub(super) fn same(&self, o: &Owner) -> bool {
        Arc::ptr_eq(&self.0, &o.0) && self.1 == o.1
    }
    pub fn cancel(&self) {
        if self
            .0
            .compare_exchange(self.1, self.1 + 1, SeqCst, SeqCst)
            .is_ok()
        {
            lock().sweep(Instant::now());
        }
    }
}
struct Target {
    hwnd: usize,
    identity: (u32, u32),
    caption: Option<String>,
}
impl Target {
    fn check(&self) -> ToolResult<()> {
        let window = HWND(self.hwnd as _);
        shell::require_input_desktop(&[window])?;
        require_foreground(window)?;
        if window_identity(window)? != self.identity
            || self.caption.as_ref().is_some_and(|v| *v != title(window))
        {
            return Err(ToolError::new(
                "WINDOW_GUARD_MISMATCH",
                "Window identity changed",
            ));
        }
        Ok(())
    }
}
struct Held {
    owner: Owner,
    target: Target,
    vk: u16,
    deadline: Instant,
    releasing: bool,
    id: u64,
}
#[derive(Default)]
struct State {
    items: Vec<Held>,
    next: u64,
    reservation: Option<Arc<Reservation>>,
}
static STATE: Mutex<State> = Mutex::new(State {
    items: Vec::new(),
    next: 0,
    reservation: None,
});
fn lock() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}
fn busy() -> ToolError {
    ToolError::new("INPUT_BUSY", "Input is held or reserved by another session")
}
fn expired() -> ToolError {
    ToolError::new(
        "HOLD_NOT_FOUND",
        "No live hold for this session and selector",
    )
}

// Exclude other AgentBridge processes in this Windows session by object lifetime.
struct Reservation(usize);
impl Reservation {
    fn take() -> ToolResult<Self> {
        unsafe {
            // Success on a fresh mutex need not clear a prior ALREADY_EXISTS.
            windows::Win32::Foundation::SetLastError(windows::Win32::Foundation::ERROR_SUCCESS);
            let h = CreateMutexW(None, false, w!("Local\\AgentBridge.DesktopInput.v1"))
                .map_err(|e| os("INPUT_BUSY", e))?;
            let exists = GetLastError() == ERROR_ALREADY_EXISTS;
            let r = Self(h.0 as usize);
            if exists {
                return Err(busy());
            }
            Ok(r)
        }
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(HANDLE(self.0 as _));
        }
    }
}
fn selector(args: &Value) -> ToolResult<u16> {
    if let Some(n) = args["key"].as_str() {
        return key_code(n, false)
            .or_else(|| key_code(n, true))
            .ok_or_else(|| ToolError::invalid("Expected one supported key or modifier"));
    }
    match args["button"]
        .as_str()
        .unwrap_or("left")
        .to_ascii_lowercase()
        .as_str()
    {
        "left" => Ok(1),
        "right" => Ok(2),
        "middle" => Ok(4),
        _ => Err(ToolError::invalid("Invalid button")),
    }
}
fn tag() -> usize {
    0x4142484c ^ std::process::id() as usize
}
fn event(vk: u16, up: bool) -> INPUT {
    let mut e = match (vk, up) {
        (1, false) => mouse_event(MOUSEEVENTF_LEFTDOWN),
        (1, true) => mouse_event(MOUSEEVENTF_LEFTUP),
        (2, false) => mouse_event(MOUSEEVENTF_RIGHTDOWN),
        (2, true) => mouse_event(MOUSEEVENTF_RIGHTUP),
        (4, false) => mouse_event(MOUSEEVENTF_MIDDLEDOWN),
        (4, true) => mouse_event(MOUSEEVENTF_MIDDLEUP),
        _ => key_event(
            vk,
            0,
            extended_key(vk)
                | if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
        ),
    };
    if vk <= 4 {
        e.Anonymous.mi.dwExtraInfo = tag()
    } else {
        e.Anonymous.ki.dwExtraInfo = tag()
    }
    e
}

// A physical transition transfers control to the user. Check again inside
// the hook to cover the interval between deciding to send up and delivery.
static ARMED: [AtomicBool; 256] = [const { AtomicBool::new(false) }; 256];
fn transition(vk: u32, ours: bool, up: bool) -> bool {
    let key = match vk {
        // Generic modifier injection is left-sided. A right-side press
        // must not strand our left modifier.
        0xa0 | 0xa2 | 0xa4 => 0x10 + (vk - 0xa0) / 2,
        _ => vk,
    };
    let Some(flag) = ARMED.get(key as usize) else {
        return false;
    };
    if !ours {
        flag.store(false, SeqCst);
        false
    } else if up {
        // SendInput may return before the hook has run.
        !flag.swap(false, SeqCst)
    } else {
        !flag.load(SeqCst)
    }
}
unsafe extern "system" fn observe(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0 {
        let entry = match w.0 as u32 {
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
                let k = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
                Some((
                    k.vkCode,
                    k.dwExtraInfo == tag() && k.flags.contains(LLKHF_INJECTED),
                ))
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
            | WM_MBUTTONUP => {
                let m = unsafe { &*(l.0 as *const MSLLHOOKSTRUCT) };
                let vk = match w.0 as u32 {
                    WM_LBUTTONDOWN | WM_LBUTTONUP => 1,
                    WM_RBUTTONDOWN | WM_RBUTTONUP => 2,
                    _ => 4,
                };
                Some((vk, m.dwExtraInfo == tag() && m.flags & LLMHF_INJECTED != 0))
            }
            _ => None,
        };
        if let Some((vk, ours)) = entry
            && transition(
                vk,
                ours,
                matches!(
                    w.0 as u32,
                    WM_KEYUP | WM_SYSKEYUP | WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP
                ),
            )
        {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, w, l) }
}
fn start() -> ToolResult<()> {
    static READY: OnceLock<bool> = OnceLock::new();
    if !READY.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let hooks = std::thread::Builder::new()
            .name("input-observer".into())
            .spawn(move || unsafe {
                let Ok(_keyboard) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(observe), None, 0)
                else {
                    return;
                };
                let Ok(_mouse) = SetWindowsHookExW(WH_MOUSE_LL, Some(observe), None, 0) else {
                    return;
                };
                let _ = tx.send(());
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    DispatchMessageW(&msg);
                }
            });
        hooks.is_ok()
            && rx.recv_timeout(Duration::from_secs(2)).is_ok()
            && std::thread::Builder::new()
                .name("input-watchdog".into())
                .spawn(|| {
                    loop {
                        std::thread::sleep(Duration::from_millis(20));
                        lock().sweep(Instant::now());
                    }
                })
                .is_ok()
    }) {
        return Err(ToolError::new(
            "INPUT_UNAVAILABLE",
            "Cannot start input observer and watchdog",
        ));
    }
    Ok(())
}
impl State {
    fn sweep(&mut self, now: Instant) {
        self.sweep_with(
            now,
            |h| h.target.check().is_ok(),
            |vk| {
                let armed = &ARMED[vk as usize];
                if armed.load(SeqCst)
                    && send_input(&[event(vk, true)], "SCREEN_INPUT_FAILED").is_err()
                {
                    return false;
                }
                true
            },
            |vk| ARMED[vk as usize].load(SeqCst),
        );
    }
    fn sweep_with(
        &mut self,
        now: Instant,
        valid: impl Fn(&Held) -> bool,
        mut release: impl FnMut(u16) -> bool,
        armed: impl Fn(u16) -> bool,
    ) {
        for i in (0..self.items.len()).rev() {
            let h = &mut self.items[i];
            h.releasing |= !h.owner.live() || now >= h.deadline || !armed(h.vk) || !valid(h);
            if h.releasing && (!armed(h.vk) || release(h.vk)) {
                self.items.remove(i);
            }
        }
        if self.items.is_empty() {
            self.reservation = None
        }
    }
    fn renew(
        &mut self,
        owner: &Owner,
        vk: u16,
        now: Instant,
        duration: Duration,
    ) -> ToolResult<()> {
        let h = self
            .items
            .iter_mut()
            .find(|h| {
                h.vk == vk
                    && h.owner.same(owner)
                    && !h.releasing
                    && owner.live()
                    && h.deadline > now
            })
            .ok_or_else(expired)?;
        h.deadline = now + duration;
        Ok(())
    }
    fn mark(&mut self, owner: &Owner, vk: Option<u16>) -> usize {
        let mut count = 0;
        for h in &mut self.items {
            if h.owner.same(owner) && vk.is_none_or(|v| v == h.vk) {
                h.releasing = true;
                count += 1;
            }
        }
        count
    }
}

pub fn execute(owner: &Owner, tool: &crate::tools::Tool, args: Value) -> ToolResult {
    tool.validate_local(
        args.as_object()
            .ok_or_else(|| ToolError::invalid("Expected object"))?,
    )?;
    let vk = selector(&args)?;
    let ms = args["leaseMs"].as_u64().unwrap_or(10000);
    let duration = Duration::from_millis(ms);
    let mut state = lock();
    state.sweep(Instant::now());
    if !owner.live() {
        if matches!(tool.name, "mouse_up" | "key_up" | "release_all") {
            return Ok(json!({"released":0}));
        }
        return Err(expired());
    }
    match tool.name {
        "mouse_up" | "key_up" | "release_all" => {
            let key = (tool.name != "release_all").then_some(vk);
            let count = state.mark(owner, key);
            if key.is_none() {
                // Fence any down already waiting for the execution lock.
                let _ = owner
                    .0
                    .compare_exchange(owner.1, owner.1 + 1, SeqCst, SeqCst);
            }
            state.sweep(Instant::now());
            if state
                .items
                .iter()
                .any(|h| h.owner.same(owner) && h.releasing)
            {
                return Err(ToolError::new(
                    "RELEASE_PENDING",
                    "Windows rejected release. Watchdog will retry",
                ));
            }
            return Ok(json!({"released":count}));
        }
        "hold_extend" => {
            state.renew(owner, vk, Instant::now(), duration)?;
            return Ok(json!({"extended":true,"leaseMs":ms}));
        }
        "mouse_down" | "key_down" => {}
        _ => unreachable!(),
    }
    let window = handle(args["expectedForegroundWindowHandle"].as_str().unwrap())?;
    let identity = window_identity(window)?;
    if args
        .get("expectedProcessId")
        .is_some_and(|v| v.as_u64() != Some(u64::from(identity.1)))
    {
        return Err(ToolError::new(
            "WINDOW_GUARD_MISMATCH",
            "Unexpected process",
        ));
    }
    let target = Target {
        hwnd: window.0 as usize,
        identity,
        caption: args["expectedWindowTitle"].as_str().map(str::to_owned),
    };
    target.check()?;
    if state
        .items
        .iter()
        .any(|h| !owner.same(&h.owner) || h.vk == vk || h.releasing || h.target.hwnd != target.hwnd)
    {
        return Err(busy());
    }
    let reservation = state.reserve()?;
    start()?;
    let point = if tool.name == "mouse_down" {
        let p = POINT {
            x: parse(args["x"].clone())?,
            y: parse(args["y"].clone())?,
        };
        let index = monitors()?
            .iter()
            .position(|m| contains(m.area, p.x, p.y))
            .ok_or_else(|| ToolError::invalid("Point outside monitors"))?;
        if args["monitorIndex"]
            .as_i64()
            .is_some_and(|i| i != index as i64)
        {
            return Err(ToolError::new("SCREEN_MONITOR_MISMATCH", "Wrong monitor"));
        }
        hit(window, p)?;
        Some(p)
    } else {
        None
    };
    let armed = &ARMED[vk as usize];
    armed.store(true, SeqCst);
    let press = || -> ToolResult<()> {
        if unsafe { GetAsyncKeyState(vk as i32) } < 0 {
            return Err(busy());
        }
        if let Some(p) = point {
            target.check()?;
            hit(window, p)?;
            unsafe { SetCursorPos(p.x, p.y) }.map_err(|e| os("SCREEN_INPUT_FAILED", e))?;
        }
        target.check()?;
        if let Some(p) = point {
            input::require_cursor(p)?;
            hit(window, p)?;
        }
        if !owner.live() || !armed.load(SeqCst) || unsafe { GetAsyncKeyState(vk as i32) } < 0 {
            return Err(busy());
        }
        send_input(&[event(vk, false)], "SCREEN_INPUT_FAILED")
    };
    if let Err(e) = press() {
        armed.store(false, SeqCst);
        return Err(e);
    }
    state.reservation = Some(reservation);
    state.next += 1;
    let id = state.next;
    state.items.push(Held {
        owner: owner.clone(),
        target,
        vk,
        deadline: Instant::now() + duration,
        releasing: false,
        id,
    });
    state.sweep(Instant::now());
    if !state.items.iter().any(|h| h.id == id && !h.releasing) {
        return Err(expired());
    }
    Ok(json!({"held":true,"leaseMs":ms,"windowHandle":hex(window)}))
}

fn hit(window: HWND, point: POINT) -> ToolResult<()> {
    if unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) } != window {
        return Err(ToolError::new(
            "SCREEN_HIT_TARGET_MISMATCH",
            "Point does not hit the expected window",
        ));
    }
    Ok(())
}

impl State {
    fn reserve(&self) -> ToolResult<Arc<Reservation>> {
        match &self.reservation {
            Some(r) => Ok(r.clone()),
            None => Reservation::take().map(Arc::new),
        }
    }
}

pub(super) fn reserve_escape() -> ToolResult<impl Drop> {
    let mut state = lock();
    state.sweep(Instant::now());
    if !state.items.is_empty() {
        return Err(busy());
    }
    Reservation::take()
}

pub struct Legacy {
    _reservation: Arc<Reservation>,
    held: Option<u64>,
}
impl Legacy {
    pub fn borrowed(&self) -> bool {
        self.held.is_some()
    }
    pub fn check(&self) -> ToolResult<()> {
        if let Some(id) = self.held {
            let mut state = lock();
            state.sweep(Instant::now());
            if !state.items.iter().any(|h| h.id == id && !h.releasing) {
                return Err(expired());
            }
        }
        Ok(())
    }
}

pub fn legacy(owner: &Owner, command: &str, args: &Value) -> ToolResult<Legacy> {
    let mut state = lock();
    state.sweep(Instant::now());
    let mut held = None;
    if !owner.live() {
        return Err(expired());
    }
    if !state.items.is_empty() {
        let window = handle(
            args["windowHandle"]
                .as_str()
                .or(args["expectedForegroundWindowHandle"].as_str())
                .ok_or_else(busy)?,
        )?;
        for h in &state.items {
            if !owner.same(&h.owner) || h.releasing || window.0 as usize != h.target.hwnd {
                return Err(busy());
            }
            match command {
                "WindowDragCommand" | "ScreenDragCommand" => {
                    if h.vk == selector(args)? {
                        held = Some(h.id)
                    }
                }
                "WindowClickCommand" | "ScreenClickCommand" => {
                    if h.vk == selector(args)? {
                        return Err(busy());
                    }
                }
                "UiPressKeyCommand" => {
                    if args["keys"]
                        .as_str()
                        .unwrap_or_default()
                        .split('+')
                        .any(|n| {
                            key_code(n.trim(), false).or_else(|| key_code(n.trim(), true))
                                == Some(h.vk)
                        })
                    {
                        return Err(busy());
                    }
                }
                "ScreenScrollCommand" | "UiTypeTextCommand" => {}
                _ => return Err(busy()),
            }
        }
    }
    Ok(Legacy {
        _reservation: state.reserve()?,
        held,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::tools::{Access, Agent, TOOLS};
    fn data(owner: &Owner, now: Instant) -> State {
        let mut s = State::default();
        for vk in [0x10, 1, 4] {
            s.items.push(Held {
                owner: owner.clone(),
                target: Target {
                    hwnd: 0,
                    identity: (0, 0),
                    caption: None,
                },
                vk,
                deadline: now + Duration::from_secs(10),
                releasing: false,
                id: vk.into(),
            })
        }
        s
    }
    #[test]
    fn lease_observer_yields_to_physical_press() {
        let vk = 0x7e;
        ARMED[vk].store(true, SeqCst);
        assert!(!transition(vk as u32, true, false));
        assert!(!transition(vk as u32, false, false));
        assert!(transition(vk as u32, true, true));
    }

    #[test]
    fn lease_validation_and_registry() {
        assert_eq!(TOOLS.iter().filter(|t| t.hold()).count(), 6);
        for t in TOOLS.iter().filter(|t| t.hold()) {
            assert!(t.access == Access::DesktopWrite)
        }
        let extend = TOOLS.iter().find(|t| t.name == "hold_extend").unwrap();
        for v in [
            json!({}),
            json!({"key":"A","button":"left"}),
            json!({"button":"side"}),
            json!({"key":"A","leaseMs":0}),
            json!({"key":"A","leaseMs":60001}),
            json!({"key":"A","leaseMs":1.5}),
            json!({"key":"A","inputOwner":"forged"}),
        ] {
            assert!(extend.validate_local(v.as_object().unwrap()).is_err())
        }
        assert!(selector(&json!({"key":"Ctrl+A"})).is_err());
        assert_eq!(selector(&json!({"key":"Control"})).unwrap(), 0x11);
    }
    #[test]
    fn lease_renewal_has_no_total_limit_or_resurrection() {
        let session = Session::default();
        let owner = session.owner();
        let mut now = Instant::now();
        let mut s = data(&owner, now);
        for _ in 0..1000 {
            s.renew(&owner, 1, now, Duration::from_secs(60)).unwrap();
            now += Duration::from_secs(59);
            s.sweep_with(now, |_| true, |_| true, |_| true);
            assert_eq!(s.items.len(), 1);
        }
        now += Duration::from_secs(1);
        assert!(s.renew(&owner, 1, now, Duration::from_secs(60)).is_err());
        s.sweep_with(now, |_| true, |_| true, |_| true);
        assert!(s.items.is_empty());
    }
    #[test]
    fn lease_disconnect_release_all_retry_and_physical_takeover() {
        let session = Session::default();
        let owner = session.owner();
        let other = Session::default();
        let now = Instant::now();
        let mut s = data(&owner, now);
        assert_eq!(s.mark(&other.owner(), None), 0);
        assert!(
            s.renew(&other.owner(), 1, now, Duration::from_secs(10))
                .is_err()
        );
        drop(session);
        assert!(!owner.live());
        let mut sent = vec![];
        s.sweep_with(
            now,
            |_| true,
            |vk| {
                sent.push(vk);
                vk != 1
            },
            |vk| vk != 4,
        );
        assert_eq!(sent, [1, 0x10]);
        assert_eq!(s.items.len(), 1);
        s.sweep_with(now, |_| true, |_| true, |_| true);
        assert_eq!(s.mark(&owner, None), 0);
    }
    #[test]
    fn lease_racing_renew_release_and_expiry() {
        let session = Session::default();
        let owner = session.owner();
        let now = Instant::now();
        for _ in 0..32 {
            let s = Mutex::new(data(&owner, now));
            let count = AtomicU64::new(0);
            std::thread::scope(|scope| {
                for i in 0..3 {
                    let (s, count, owner) = (&s, &count, &owner);
                    scope.spawn(move || {
                        let mut s = s.lock().unwrap();
                        if i == 0 {
                            let _ = s.renew(owner, 1, now, Duration::from_secs(60));
                        }
                        if i == 1 {
                            s.mark(owner, None);
                        }
                        s.sweep_with(
                            now + Duration::from_secs(11),
                            |_| true,
                            |_| {
                                count.fetch_add(1, SeqCst);
                                true
                            },
                            |_| true,
                        );
                    });
                }
            });
            assert!(s.into_inner().unwrap().items.is_empty());
            assert_eq!(count.load(SeqCst), 3);
        }
    }

    pub(crate) fn windows_fixture(window: &str, peer: &str) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let agent = Arc::new(Agent::new(
            crate::files::Workspaces::new(vec![]).unwrap(),
            true,
        ));
        let call = |name: &str, args: Value| {
            let tool = TOOLS.iter().find(|t| t.name == name).unwrap();
            rt.block_on(agent.execute(tool, args))
        };
        let down = |key: &str, ms: u64| json!({"expectedForegroundWindowHandle":window,"expectedProcessId":std::process::id(),"key":key,"leaseMs":ms});
        let check = |vk: i32, pressed: bool| {
            assert!(
                wait_until(Duration::from_secs(1), || (unsafe { GetAsyncKeyState(vk) }
                    < 0)
                    == pressed),
                "VK {vk} expected down={pressed}"
            )
        };
        let area = rect(handle(window).unwrap()).unwrap();
        let (x, y) = (area.left + 75, area.bottom - 25);
        let mouse = json!({"expectedForegroundWindowHandle":window,"x":x,"y":y});
        let drag = json!({"expectedForegroundWindowHandle":window,"startX":x,"startY":y,"endX":x+10,"endY":y,"durationMs":40});
        let mut invalid = down("F24", 1000);
        invalid["expectedWindowTitle"] = json!("wrong");
        assert!(call("key_down", invalid).is_err());
        call("key_down", down("F24", 250)).unwrap();
        check(0x87, true);
        call("hold_extend", json!({"key":"F24","leaseMs":550})).unwrap();
        std::thread::sleep(Duration::from_millis(320));
        assert!(unsafe { GetAsyncKeyState(0x87) } < 0);
        check(0x87, false);
        assert!(call("hold_extend", json!({"key":"F24"})).is_err());
        assert_eq!(call("mouse_down", mouse.clone()).unwrap()["leaseMs"], 10000);
        check(1, true);
        let mut with_image = drag.clone();
        with_image["autoScreenshot"] = json!("window");
        assert_eq!(
            call("screen_drag", with_image).unwrap()["feedback"]["status"],
            "captured"
        );
        check(1, true);
        call("window_drag",json!({"windowHandle":window,"startX":x+10-area.left,"startY":y-area.top,"endX":x-area.left,"endY":y-area.top,"durationMs":40})).unwrap();
        check(1, true);
        assert_eq!(call("mouse_up", json!({})).unwrap()["released"], 1);
        check(1, false);
        call("screen_drag", drag.clone()).unwrap();
        check(1, false);
        let mut short = mouse.clone();
        short["leaseMs"] = json!(180);
        call("mouse_down", short).unwrap();
        let mut long_drag = drag;
        long_drag["durationMs"] = json!(550);
        assert_eq!(
            call("screen_drag", long_drag).unwrap_err().code(),
            "HOLD_NOT_FOUND"
        );
        check(1, false);
        call("key_down", down("F23", 60000)).unwrap();
        call("key_down", down("F24", 60000)).unwrap();
        check(0x86, true);
        check(0x87, true);
        let other = Session::default();
        let release = TOOLS.iter().find(|t| t.name == "release_all").unwrap();
        assert_eq!(
            rt.block_on(agent.execute_as(release, json!({}), other.owner()))
                .unwrap()["released"],
            0
        );
        assert!(call("ui_hotkey", json!({"windowHandle":window,"keys":"F23"})).is_err());
        check(0x86, true);
        call("mouse_down", mouse.clone()).unwrap();
        let mut middle = mouse;
        middle["button"] = json!("middle");
        call("mouse_down", middle).unwrap();
        check(4, true);
        assert_eq!(call("release_all", json!({})).unwrap()["released"], 4);
        check(4, false);
        assert_eq!(call("release_all", json!({})).unwrap()["released"], 0);
        check(1, false);
        check(0x86, false);
        check(0x87, false);
        call("key_down", down("F24", 60000)).unwrap();
        check(0x87, true);
        assert_eq!(call("key_up", json!({"key":"F24"})).unwrap()["released"], 1);
        check(0x87, false);
        call("key_down", down("F24", 60000)).unwrap();
        check(0x87, true);
        agent.input.cancel();
        check(0x87, false);
        {
            let connection = Session::default();
            let tool = TOOLS.iter().find(|t| t.name == "key_down").unwrap();
            rt.block_on(agent.execute_as(tool, down("F24", 60000), connection.owner()))
                .unwrap();
            check(0x87, true);
        }
        check(0x87, false);
        call("key_down", down("F23", 60000)).unwrap();
        check(0x86, true);
        call("window_focus", json!({"windowHandle":peer})).unwrap();
        check(0x86, false);
        assert_eq!(call("key_up", json!({"key":"F23"})).unwrap()["released"], 0);
    }
}
