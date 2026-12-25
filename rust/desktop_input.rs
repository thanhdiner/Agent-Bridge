use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    window_handle: Option<String>,
    expected_foreground_window_handle: Option<String>,
    expected_process_id: Option<u32>,
    expected_window_title: Option<String>,
    x: Option<i32>,
    y: Option<i32>,
    start_x: Option<i32>,
    start_y: Option<i32>,
    end_x: Option<i32>,
    end_y: Option<i32>,
    monitor_index: Option<i32>,
    start_monitor_index: Option<i32>,
    end_monitor_index: Option<i32>,
    button: Option<String>,
    click_count: Option<i32>,
    duration_ms: Option<i32>,
    steps: Option<i32>,
    notches: Option<i32>,
    direction: Option<String>,
}

struct Target<'a> {
    window: HWND,
    process: u32,
    title: &'a str,
    expected_title: Option<&'a str>,
}

impl Target<'_> {
    fn guard(&self, point: Option<POINT>) -> ToolResult<HWND> {
        if unsafe { GetForegroundWindow() } != self.window
            || pid(self.window) != self.process
            || self
                .expected_title
                .is_some_and(|value| value != title(self.window))
        {
            return Err(ToolError::new(
                "SCREEN_FOREGROUND_MISMATCH",
                "The expected foreground window changed",
            ));
        }
        if let Some(point) = point {
            let hit = unsafe { WindowFromPoint(point) };
            if unsafe { GetAncestor(hit, GA_ROOT) } != self.window {
                return Err(ToolError::new(
                    "SCREEN_HIT_TARGET_MISMATCH",
                    "Point does not hit the expected window",
                ));
            }
            return Ok(hit);
        }
        Ok(self.window)
    }

    fn description(&self) -> Value {
        let root = unsafe { GetAncestor(self.window, GA_ROOTOWNER) };
        json!({"expectedForegroundWindowHandle":hex(self.window),"actualForegroundWindowHandle":hex(unsafe { GetForegroundWindow() }),
            "expectedRootOwnerWindowHandle":hex(root),"actualRootOwnerWindowHandle":hex(root),
            "title":self.title,"processId":self.process,
            "processName":processes().ok().and_then(|mut names| names.remove(&self.process)).unwrap_or_default()})
    }
}

pub(super) fn execute(command: &str, input: Value, legacy: Option<&holds::Legacy>) -> ToolResult {
    let args: Args = parse(input)?;
    if command == "ScreenMouseMoveCommand"
        && (args.window_handle.is_some()
            || args.expected_foreground_window_handle.is_none()
            || args.expected_process_id.is_none_or(|pid| pid == 0))
    {
        return Err(ToolError::invalid(
            "Hover requires a foreground HWND and a positive PID",
        ));
    }
    let handle_value = args
        .window_handle
        .as_ref()
        .or(args.expected_foreground_window_handle.as_ref())
        .ok_or_else(|| ToolError::invalid("Missing window handle"))?;
    let window = handle(handle_value)?;
    let process = pid(window);
    let caption = title(window);
    if args
        .expected_process_id
        .is_some_and(|value| value != process)
        || args
            .expected_window_title
            .as_deref()
            .is_some_and(|value| value != caption)
    {
        return Err(ToolError::new(
            "WINDOW_GUARD_MISMATCH",
            "Window identity does not match the requested target",
        ));
    }
    let target = Target {
        window,
        process,
        title: &caption,
        expected_title: args.expected_window_title.as_deref(),
    };
    let relative = args.window_handle.is_some();
    let previous = unsafe { GetForegroundWindow() };
    let minimized = unsafe { IsIconic(window) }.as_bool();
    if relative {
        focus(window)?;
    }
    let area = rect(window)?;
    let point = |x: Option<i32>, y: Option<i32>| -> ToolResult<POINT> {
        let x = x.ok_or_else(|| ToolError::invalid("Missing X coordinate"))?;
        let y = y.ok_or_else(|| ToolError::invalid("Missing Y coordinate"))?;
        let value = if relative {
            if x < 0 || y < 0 || x >= area.right - area.left || y >= area.bottom - area.top {
                return Err(ToolError::invalid(
                    "The relative point is outside the window",
                ));
            }
            POINT {
                x: area.left + x,
                y: area.top + y,
            }
        } else {
            POINT { x, y }
        };
        Ok(value)
    };
    let monitors = monitors()?;
    let identify = |point: POINT, expected: Option<i32>| -> ToolResult<usize> {
        let index = monitors
            .iter()
            .position(|info| contains(info.area, point.x, point.y))
            .ok_or_else(|| {
                ToolError::new(
                    "SCREEN_POINT_OUT_OF_BOUNDS",
                    "Point is outside the physical monitors",
                )
            })?;
        if expected.is_some_and(|value| value != index as i32) {
            return Err(ToolError::new(
                "SCREEN_MONITOR_MISMATCH",
                "Point is outside the requested monitor",
            ));
        }
        Ok(index)
    };
    match command {
        "WindowClickCommand" => {
            let pt = point(args.x, args.y)?;
            let info = click(Click {
                expected_foreground_window_handle: hex(window),
                expected_hit_window_handle: None,
                x: pt.x,
                y: pt.y,
                button: args.button,
                click_count: args.click_count,
                monitor_index: None,
                expected_process_id: Some(process),
                expected_window_title: args.expected_window_title,
            })?;
            Ok(
                json!({"windowHandle":hex(window),"title":caption,"processId":process,"processName":info["guard"]["processName"],
                "bounds":bounds(area),"x":args.x,"y":args.y,"screenX":pt.x,"screenY":pt.y,
                "button":info["button"],"clickCount":info["clickCount"],"wasMinimized":minimized,
                "restored":minimized && !unsafe { IsIconic(window) }.as_bool(),
                "previousForegroundWindow":hex(previous),"isForeground":unsafe { GetForegroundWindow() }==window,"clicked":true}),
            )
        }
        "ScreenMouseMoveCommand" => {
            let pt = point(args.x, args.y)?;
            let index = identify(pt, args.monitor_index)?;
            shell::require_input_desktop(&[window])?;
            target.guard(Some(pt))?;
            if [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
                .iter()
                .any(|key| unsafe { GetAsyncKeyState(key.0 as i32) } < 0)
            {
                return Err(ToolError::new(
                    "INPUT_BUSY",
                    "Release mouse buttons before hovering",
                ));
            }
            cursor(pt)?;
            let hit = target.guard(Some(pt))?;
            require_cursor(pt)?;
            Ok(
                json!({"guard":target.description(),"x":pt.x,"y":pt.y,"monitorIndex":index,
                "hitWindowHandle":hex(hit),"moved":true,"clicked":false}),
            )
        }
        "ScreenScrollCommand" => {
            let pt = point(args.x, args.y)?;
            let index = identify(pt, args.monitor_index)?;
            let notches = within(args.notches.unwrap_or(3), 1, 20, "notches")?;
            let direction = args.direction.as_deref().unwrap_or_default();
            let (flag, delta) = match direction {
                "up" => (MOUSEEVENTF_WHEEL, 1),
                "down" => (MOUSEEVENTF_WHEEL, -1),
                "left" => (MOUSEEVENTF_HWHEEL, -1),
                "right" => (MOUSEEVENTF_HWHEEL, 1),
                _ => {
                    return Err(ToolError::invalid(
                        "direction must be up, down, left, or right",
                    ));
                }
            };
            target.guard(Some(pt))?;
            cursor(pt)?;
            let hit = target.guard(Some(pt))?;
            require_cursor(pt)?;
            let mut event = mouse_event(flag);
            event.Anonymous.mi.mouseData = (delta * notches * 120) as u32;
            send_input(&[event], "SCREEN_INPUT_FAILED")?;
            Ok(
                json!({"guard":target.description(),"virtualScreenBounds":bounds(virtual_screen(&monitors)),
                "x":pt.x,"y":pt.y,"monitorIndex":index,"direction":direction,"notches":notches,
                "hitWindowHandle":hex(hit),"hitRootOwnerWindowHandle":hex(unsafe { GetAncestor(hit, GA_ROOTOWNER) }),
                "scrolled":true}),
            )
        }
        "WindowDragCommand" | "ScreenDragCommand" => {
            let start = point(args.start_x, args.start_y)?;
            let end = point(args.end_x, args.end_y)?;
            let start_monitor = identify(start, args.start_monitor_index)?;
            let end_monitor = identify(end, args.end_monitor_index)?;
            let button = args
                .button
                .as_deref()
                .unwrap_or("left")
                .to_ascii_lowercase();
            let (down, up) = match button.as_str() {
                "left" => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
                _ => return Err(ToolError::invalid("button must be left, right, or middle")),
            };
            let steps = within(args.steps.unwrap_or(20), 1, 240, "steps")?;
            let duration = within(args.duration_ms.unwrap_or(300), 0, 10_000, "durationMs")?;
            let path = (1..=steps)
                .map(|part| {
                    let lerp = |a: i32, b: i32| {
                        (i64::from(a)
                            + (i64::from(b) - i64::from(a)) * i64::from(part) / i64::from(steps))
                            as i32
                    };
                    let pt = POINT {
                        x: lerp(start.x, end.x),
                        y: lerp(start.y, end.y),
                    };
                    identify(pt, None)?;
                    Ok(pt)
                })
                .collect::<ToolResult<Vec<_>>>()?;
            target.guard(Some(start))?;
            if let Some(guard) = legacy {
                guard.check()?
            }
            cursor(start)?;
            let start_hit = target.guard(Some(start))?;
            require_cursor(start)?;
            let borrowed = legacy.is_some_and(holds::Legacy::borrowed);
            if let Some(guard) = legacy {
                guard.check()?
            }
            if !borrowed {
                send_input(&[mouse_event(down)], "SCREEN_INPUT_FAILED")?;
            }
            let mut release = Release((!borrowed).then_some(up));
            let clock = std::time::Instant::now();
            for (index, pt) in path.into_iter().enumerate() {
                let until =
                    Duration::from_millis(duration as u64 * (index + 1) as u64 / steps as u64);
                std::thread::sleep(until.saturating_sub(clock.elapsed()));
                target.guard(None)?;
                if let Some(guard) = legacy {
                    guard.check()?
                }
                cursor(pt)?;
            }
            target.guard(None)?;
            require_cursor(end)?;
            if !borrowed {
                send_input(&[mouse_event(up)], "SCREEN_INPUT_FAILED")?;
            }
            release.0 = None;
            if relative {
                let info = target.description();
                Ok(
                    json!({"windowHandle":hex(window),"title":caption,"processId":process,"processName":info["processName"],
                    "initialBounds":bounds(area),"finalBounds":bounds(rect(window)?),
                    "startX":args.start_x,"startY":args.start_y,"endX":args.end_x,"endY":args.end_y,
                    "startScreenX":start.x,"startScreenY":start.y,"endScreenX":end.x,"endScreenY":end.y,
                    "button":button,"durationMs":duration,"steps":steps,"previousForegroundWindow":hex(previous),
                    "wasMinimized":minimized,"restored":minimized && !unsafe { IsIconic(window) }.as_bool(),
                    "isForeground":unsafe { GetForegroundWindow() }==window,"dragged":true}),
                )
            } else {
                Ok(
                    json!({"guard":target.description(),"virtualScreenBounds":bounds(virtual_screen(&monitors)),
                    "startX":start.x,"startY":start.y,"endX":end.x,"endY":end.y,"startMonitorIndex":start_monitor,
                    "endMonitorIndex":end_monitor,"startHitWindowHandle":hex(start_hit),
                    "button":button,"durationMs":duration,"steps":steps,"dragged":true}),
                )
            }
        }
        _ => unreachable!("registered pointer command"),
    }
}

fn cursor(point: POINT) -> ToolResult<()> {
    unsafe { SetCursorPos(point.x, point.y) }.map_err(|error| os("SCREEN_INPUT_FAILED", error))
}

pub(super) fn require_cursor(expected: POINT) -> ToolResult<()> {
    let mut current = POINT::default();
    unsafe { GetCursorPos(&mut current) }.map_err(|error| os("SCREEN_INPUT_FAILED", error))?;
    if current.x != expected.x || current.y != expected.y {
        return Err(ToolError::new(
            "SCREEN_CURSOR_MISMATCH",
            "The cursor moved before input was applied",
        ));
    }
    Ok(())
}

struct Release(Option<MOUSE_EVENT_FLAGS>);

impl Drop for Release {
    fn drop(&mut self) {
        if let Some(up) = self.0 {
            let _ = send_input(&[mouse_event(up)], "SCREEN_INPUT_FAILED");
        }
    }
}
