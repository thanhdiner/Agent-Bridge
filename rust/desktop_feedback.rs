//! Post-action feedback scoped to the authorized session and foreground window.
use super::*;
use std::time::Instant;
#[path = "desktop_cache.rs"]
mod cache;
use cache::Mode;
pub(crate) use cache::{Cache, MODES, save_mode, selected};

pub(crate) fn supported(command: &str) -> bool {
    matches!(
        command,
        "ScreenClickCommand"
            | "WindowClickCommand"
            | "WindowFocusCommand"
            | "ScreenDragCommand"
            | "WindowDragCommand"
            | "ScreenMouseMoveCommand"
            | "ScreenScrollCommand"
            | "UiTypeTextCommand"
            | "UiPressKeyCommand"
    )
}

struct Target<'a> {
    expiry: u64,
    hwnd: HWND,
    identity: (u32, u32),
    owner: &'a holds::Owner,
    caption: Option<String>,
}

impl Target<'_> {
    fn check(&self) -> ToolResult<RECT> {
        shell::require_input_desktop(&[self.hwnd])?;
        require_foreground(self.hwnd)?;
        let mut affinity = 0;
        if unsafe { GetWindowDisplayAffinity(self.hwnd, &mut affinity) }.is_err() || affinity != 0 {
            return Err(ToolError::new(
                "WINDOW_CAPTURE_PROTECTED",
                "Window capture not permitted",
            ));
        }
        if !self.owner.live()
            || self.expiry <= jsonwebtoken::get_current_timestamp()
            || window_identity(self.hwnd)? != self.identity
            || self
                .caption
                .as_ref()
                .is_some_and(|s| *s != title(self.hwnd))
            || unsafe { IsIconic(self.hwnd).as_bool() || !IsWindowVisible(self.hwnd).as_bool() }
            || cloaked(self.hwnd)
        {
            return Err(ToolError::new(
                "WINDOW_GUARD_MISMATCH",
                "Screenshot target changed",
            ));
        }
        rect(self.hwnd)
    }

    fn frame(&self, max_w: i32, max_h: i32, allow_compositor: bool) -> ToolResult<Frame> {
        let area = self.check()?;
        let (w, h) = (area.right - area.left, area.bottom - area.top);
        if w <= 0 || h <= 0 {
            return Err(ToolError::invalid("Empty target"));
        }
        let scale = 1f64
            .min(max_w as f64 / w as f64)
            .min(max_h as f64 / h as f64);
        let width = ((w as f64 * scale) as i32).max(1);
        let height = ((h as f64 * scale) as i32).max(1);
        // A window DC is window-relative. Never fall back to the virtual desktop.
        let rgb = capture_rgb(
            RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            width,
            height,
            Some(self.hwnd),
        )?;
        if self.check()? != area {
            return Err(ToolError::new(
                "WINDOW_GUARD_MISMATCH",
                "Window moved during capture",
            ));
        }
        // A composited surface may return success from StretchBlt but no pixels.
        // Retry only the same HWND. Never sample the desktop behind it.
        if black_frame(&rgb) {
            if !allow_compositor {
                return Err(ToolError::new(
                    "WINDOW_CAPTURE_UNAVAILABLE",
                    "Empty window DC",
                ));
            }
            let frame = self.render_window(area, width, height)?;
            if self.check()? != area {
                return Err(ToolError::new(
                    "WINDOW_GUARD_MISMATCH",
                    "Window moved during render",
                ));
            }
            return Ok(frame);
        }
        Ok(Frame {
            compositor: false,
            width,
            height,
            rgb,
            area,
        })
    }
}

impl Target<'_> {
    fn render_window(&self, area: RECT, width: i32, height: i32) -> ToolResult<Frame> {
        use std::sync::{Mutex, mpsc};
        // PrintWindow is synchronous. Limit hung renderers to a single worker.
        static RENDER: Mutex<()> = Mutex::new(());
        let unavailable = || ToolError::new("WINDOW_CAPTURE_UNAVAILABLE", "No usable window frame");
        let (w, h) = (area.right - area.left, area.bottom - area.top);
        if w > 8192 || h > 8192 || w * h > 9_000_000 {
            return Err(unavailable());
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let (hwnd, identity, owner, caption, expiry) = (
            self.hwnd.0 as usize,
            self.identity,
            self.owner.clone(),
            self.caption.clone(),
            self.expiry,
        );
        std::thread::Builder::new()
            .name("window-render".into())
            .spawn(move || {
                let Ok(_lock) = RENDER.try_lock() else { return };
                let t = Target {
                    hwnd: HWND(hwnd as _),
                    identity,
                    owner: &owner,
                    caption,
                    expiry,
                };
                if t.check().ok() != Some(area) || unsafe { IsHungAppWindow(t.hwnd).as_bool() } {
                    return;
                }
                let Ok(src) = capture_surface(area, w, h, Some(t.hwnd), true) else {
                    return;
                };
                if t.check().ok() != Some(area) {
                    return;
                }
                if (width, height) == (w, h) && !black_frame(&src) {
                    let _ = tx.send(Frame {
                        width,
                        height,
                        rgb: src,
                        area,
                        compositor: true,
                    });
                    return;
                }
                let mut rgb = vec![0; (width * height * 3) as usize];
                for (y, row) in rgb.chunks_exact_mut(width as usize * 3).enumerate() {
                    let sy = (2 * y + 1) * h as usize / (2 * height as usize);
                    for (x, p) in row.chunks_exact_mut(3).enumerate() {
                        let sx = (2 * x + 1) * w as usize / (2 * width as usize);
                        let i = (sy * w as usize + sx) * 3;
                        p.copy_from_slice(&src[i..i + 3]);
                    }
                }
                if !black_frame(&rgb) {
                    let _ = tx.send(Frame {
                        width,
                        height,
                        rgb,
                        area,
                        compositor: true,
                    });
                }
            })
            .map_err(|_| unavailable())?;
        rx.recv_timeout(Duration::from_millis(950))
            .map_err(|_| unavailable())
    }
}

// PrintWindow works on the whole HWND. Return only the requested subrectangle.
pub(super) fn compositor_crop(hwnd: HWND, region: RECT) -> ToolResult<Vec<u8>> {
    let session = holds::Session::default();
    let owner = session.owner();
    let target = Target {
        hwnd,
        identity: window_identity(hwnd)?,
        owner: &owner,
        caption: None,
        expiry: u64::MAX,
    };
    let outer = target.check()?;
    let w = outer.right - outer.left;
    let h = outer.bottom - outer.top;
    if region.left < 0 || region.top < 0 || region.right > w || region.bottom > h {
        return Err(ToolError::new(
            "WINDOW_GUARD_MISMATCH",
            "Window changed before render",
        ));
    }
    let frame = target.render_window(outer, w, h)?;
    let mut pixels = Vec::with_capacity(
        ((region.right - region.left) * (region.bottom - region.top) * 4) as usize,
    );
    for y in region.top..region.bottom {
        let row =
            &frame.rgb[((y * w + region.left) * 3) as usize..((y * w + region.right) * 3) as usize];
        for c in row.chunks_exact(3) {
            pixels.extend_from_slice(&[c[2], c[1], c[0], 0]);
        }
    }
    if black_frame(&pixels) || target.check()? != outer {
        return Err(ToolError::new(
            "WINDOW_CAPTURE_UNAVAILABLE",
            "No usable window frame",
        ));
    }
    Ok(pixels)
}

fn black_frame(rgb: &[u8]) -> bool {
    rgb.iter().all(|&v| v == 0)
}

struct Frame {
    compositor: bool,
    width: i32,
    height: i32,
    rgb: Vec<u8>,
    area: RECT,
}

fn significant(before: &Frame, after: &Frame) -> bool {
    if before.area != after.area || (before.width, before.height) != (after.width, after.height) {
        return true;
    }
    let total = before.rgb.len() / 3;
    // Ignore subpixel noise. Also catch small, localized changes such as a checkbox.
    let stride = (before.width as usize).div_ceil(16);
    let mut tiles = vec![0u16; stride * (before.height as usize).div_ceil(16)];
    let mut changed = 0;
    for (i, (a, b)) in before
        .rgb
        .chunks_exact(3)
        .zip(after.rgb.chunks_exact(3))
        .enumerate()
    {
        if a.iter().zip(b).any(|(x, y)| x.abs_diff(*y) >= 24) {
            changed += 1;
            let tile = (i / before.width as usize / 16) * stride + (i % before.width as usize) / 16;
            tiles[tile] += 1;
            if tiles[tile] >= 32 || changed * 200 >= total {
                return true;
            }
        }
    }
    false
}

fn compose(frames: &[Frame]) -> ToolResult<(Vec<u8>, i32, i32)> {
    let first = &frames[0];
    if frames.len() == 1 {
        return Ok((
            encode_png(&first.rgb, first.width, first.height)?,
            first.width,
            first.height,
        ));
    }
    let (w, h) = (first.width as usize, first.height as usize);
    let mut rgb = vec![0; w * h * 3 * frames.len()];
    for (i, f) in frames.iter().enumerate() {
        if f.area != first.area {
            return Err(ToolError::new(
                "WINDOW_GUARD_MISMATCH",
                "Window moved between frames",
            ));
        }
        for (y, row) in f.rgb.chunks_exact(w * 3).enumerate() {
            let offset = ((i / 2 * h + y) * 2 + i % 2) * w * 3;
            rgb[offset..offset + row.len()].copy_from_slice(row);
        }
    }
    let (width, height) = (first.width * 2, first.height * (frames.len() as i32 / 2));
    Ok((encode_png(&rgb, width, height)?, width, height))
}

fn finish(
    target: &Target<'_>,
    mode: &str,
    baseline: ToolResult<Option<Frame>>,
    start: Instant,
    data: &mut Value,
    realtime: Option<&Cache>,
) -> ToolResult<()> {
    if mode == "screen" {
        std::thread::sleep(Duration::from_millis(45).saturating_sub(start.elapsed()));
        let area = target.check()?;
        // Same bounded virtual-screen path as screen_screenshot. Never forward
        // caller-supplied geometry, handles or monitor indices to this path.
        let mut shot = screenshot(parse(json!({}))?)?;
        if target.check()? != area {
            return Err(ToolError::new(
                "WINDOW_GUARD_MISMATCH",
                "Target moved during capture",
            ));
        }
        let png = shot
            .as_object_mut()
            .and_then(|o| o.remove("pngBase64"))
            .ok_or_else(|| ToolError::new("SCREEN_SCREENSHOT_FAILED", "Missing screen image"))?;
        shot["mode"] = json!("screen");
        shot["backend"] = json!("ScreenBitBlt");
        shot["status"] = json!("captured");
        shot["frames"] = json!(1);
        shot["columns"] = json!(1);
        shot["frameMs"] = json!([start.elapsed().as_millis()]);
        data["feedback"] = shot;
        data["pngBase64"] = png;
        return Ok(());
    }
    let baseline = baseline?;
    let mut frames = Vec::new();
    let mut times = Vec::new();
    let sheet = mode == "sheet";
    let mut backend = "GDI-direct";
    for i in 0..if sheet { 6 } else { 1 } {
        let cached = realtime.and_then(|cache| cache.fresh(target, start));
        let f = if let Some((f, source)) = cached {
            backend = source;
            f
        } else {
            if realtime.is_some() {
                backend = "GDI-fallback";
            }
            std::thread::sleep(Duration::from_millis(45 + i * 100).saturating_sub(start.elapsed()));
            if sheet {
                target.frame(480, 300, true)?
            } else {
                target.frame(1280, 800, true)?
            }
        };
        if f.compositor && backend != "WGC-D3D11" {
            backend = "PrintWindow";
        }
        times.push(start.elapsed().as_millis());
        if let Some(b) = baseline.as_ref()
            && !significant(b, &f)
        {
            data["feedback"] = json!({"mode":mode,"status":"unchanged","frameMs":times});
            return Ok(());
        }
        frames.push(f);
    }
    let (png, w, h) = compose(&frames)?;
    if target.check()? != frames[0].area {
        return Err(ToolError::new(
            "WINDOW_GUARD_MISMATCH",
            "Window changed after capture",
        ));
    }
    if png.len() > 6 * 1024 * 1024 {
        return Err(ToolError::new(
            "SCREEN_SCREENSHOT_TOO_LARGE",
            "Feedback too large",
        ));
    }
    data["feedback"] = json!({"mode":mode,"status":"captured","backend":backend,"windowHandle":hex(target.hwnd),
        "bounds":bounds(frames[0].area),"width":w,"height":h,"frames":frames.len(),
        "columns":if sheet {2} else {1},"frameMs":times,"byteLength":png.len(),
        "mimeType":"image/png","sha256":sha256(&png)});
    data["pngBase64"] = json!(STANDARD.encode(png));
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct Permit {
    pub expiry: u64,
    pub screen: bool,
}

pub(crate) fn execute(
    command: &str,
    mut args: Value,
    owner: &holds::Owner,
    cache: &Cache,
    permit: Option<Permit>,
) -> ToolResult {
    if !supported(command) {
        return Err(ToolError::invalid("Unsupported autoScreenshot command"));
    }
    let explicit = args
        .as_object_mut()
        .and_then(|a| a.remove("autoScreenshot"));
    let preference = if permit.is_some()
        && explicit.is_none()
        && args.get("expectedHitWindowHandle").is_none()
    {
        selected()
    } else {
        Mode::Manual
    };
    let realtime = preference == Mode::Realtime;
    if !realtime || command == "UiTypeTextCommand" {
        cache.stop();
    }
    let screen = preference == Mode::Auto && permit.is_some_and(|p| p.screen);
    let mode = explicit.unwrap_or_else(|| {
        json!(if preference == Mode::Manual {
            "off"
        } else {
            "window"
        })
    });
    let mode = match mode.as_str() {
        Some("window") if screen => "screen",
        Some(s @ ("off" | "window" | "adaptive" | "sheet")) => s,
        _ => return Err(ToolError::invalid("Invalid autoScreenshot")),
    };
    // Focus has no physical input reservation in the original path.
    let legacy = (command != "WindowFocusCommand")
        .then(|| holds::legacy(owner, command, &args))
        .transpose()?;
    if mode == "off" {
        return scoped(command, args, legacy.as_ref());
    }
    let key = if command.starts_with("Screen") {
        "expectedForegroundWindowHandle"
    } else {
        "windowHandle"
    };
    let hwnd = handle(
        args[key]
            .as_str()
            .ok_or_else(|| ToolError::invalid("Missing screenshot target"))?,
    )?;
    if let Some(hit) = args["expectedHitWindowHandle"].as_str()
        && handle(hit)? != hwnd
    {
        return Err(ToolError::invalid(
            "A separate Shell target cannot request autoScreenshot",
        ));
    }
    let target = Target {
        expiry: permit.map_or(u64::MAX, |p| p.expiry),
        hwnd,
        identity: window_identity(hwnd)?,
        owner,
        caption: args["expectedWindowTitle"].as_str().map(str::to_owned),
    };
    cache.retain(&target);
    if let Some(expected) = args["expectedProcessId"].as_u64()
        && expected != u64::from(target.identity.1)
    {
        return Err(ToolError::new(
            "WINDOW_GUARD_MISMATCH",
            "Unexpected process",
        ));
    }
    let started = Instant::now();
    let baseline = if mode == "adaptive" {
        target.frame(1280, 800, true).map(Some)
    } else {
        Ok(None)
    };
    let mut data = scoped(command, args, legacy.as_ref())?;
    drop(legacy);
    let after = Instant::now();
    // Input already succeeded. Preserve that result on capture failure to prevent duplicate actions.
    if data["isPassword"] == true {
        data["feedback"] = json!({"mode":mode,"status":"skipped","code":"PASSWORD_CONTROL"});
        cache.stop();
    } else if let Err(e) = finish(
        &target,
        mode,
        baseline,
        after,
        &mut data,
        realtime.then_some(cache),
    ) {
        cache.stop();
        data["feedback"] = json!({"mode":mode,"status":"skipped","code":e.code()});
    }
    data["feedback"]["afterInputMs"] = json!(after.elapsed().as_millis());
    data["feedback"]["totalMs"] = json!(started.elapsed().as_millis());
    Ok(data)
}

/// Private pipe to the local dev fixture. No tool arguments come from the network.
#[cfg(feature = "dev-capture")]
pub(crate) async fn fixture_worker() -> anyhow::Result<()> {
    use crate::tools::{Agent, TOOLS};
    use std::{
        io::{BufRead, Write},
        sync::Arc,
    };
    enable_physical_coordinates();
    let hwnd = handle(&std::env::var("CAPTURE_FIXTURE_HWND")?)
        .map_err(|_| anyhow::anyhow!("invalid fixture"))?;
    let process: u32 = std::env::var("CAPTURE_FIXTURE_PID")?.parse()?;
    let agent = Arc::new(Agent::new(crate::files::Workspaces::new(vec![])?, true));
    for line in std::io::stdin().lock().lines().take(40) {
        let op = line?;
        let result = async {
            let area = rect(hwnd)?;
            if pid(hwnd) != process || area.right-area.left != 400 || area.bottom-area.top != 160 {
                return Err(ToolError::invalid("Invalid fixture"));
            }
            if matches!(op.as_str(), "window" | "off") && require_foreground(hwnd).is_err() {
                // Activate only the inert corner of the topmost fixture, as in the Win32 test.
                let previous = unsafe { GetForegroundWindow() };
                shell::require_input_desktop(&[hwnd, previous])?;
                let p = POINT {x:area.left+12,y:area.top+12};
                unsafe { SetCursorPos(p.x,p.y) }.map_err(|e|os("SCREEN_INPUT_FAILED",e))?;
                input::require_cursor(p)?;
                if unsafe { GetAncestor(WindowFromPoint(p),GA_ROOT) } != hwnd
                    || unsafe { GetForegroundWindow() } != previous || pid(hwnd) != process {
                    return Err(ToolError::invalid("Fixture obscured"));
                }
                send_input(&[mouse_event(MOUSEEVENTF_LEFTDOWN),mouse_event(MOUSEEVENTF_LEFTUP)],"SCREEN_INPUT_FAILED")?;
                wait_until(Duration::from_millis(500),||require_foreground(hwnd).is_ok());
            }
            require_foreground(hwnd)?;
            let (name,args) = match op.as_str() {
                "window" | "off" => ("screen_click",json!({"expectedForegroundWindowHandle":hex(hwnd),
                    "expectedProcessId":process,"x":area.left+200,"y":area.top+80,"autoScreenshot":op})),
                "snapshot" => ("window_screenshot",json!({"windowHandle":hex(hwnd)})),
                _ => return Err(ToolError::invalid("Invalid operation")),
            };
            let tool = TOOLS.iter().find(|t| t.name == name).unwrap();
            tool.validate_local(args.as_object().unwrap())?;
            let data = agent.execute(tool, args).await?;
            require_foreground(hwnd)?;
            if pid(hwnd) != process || rect(hwnd)? != area {
                return Err(ToolError::invalid("Fixture changed"));
            }
            Ok(crate::shared::success(data))
        }.await;
        let response = match result {
            Ok(r) => json!(r),
            Err(e) => json!({"error":e.code()}),
        };
        println!("{response}");
        std::io::stdout().flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "requires consent to sample the full virtual desktop in RAM"]
    async fn desktop_auto_screen_probe() {
        use crate::tools::{Agent, TOOLS};
        enable_physical_coordinates();
        let id: u32 = std::env::var("AB_PROBE_PID").unwrap().parse().unwrap();
        let hwnd = handle(&std::env::var("AB_PROBE_HWND").unwrap()).unwrap();
        assert_eq!(pid(hwnd), id);
        assert!(processes().unwrap()[&id].eq_ignore_ascii_case("ChatGPT"));
        assert_eq!(selected(), Mode::Auto);
        let a = std::sync::Arc::new(Agent::new(
            crate::files::Workspaces::new(vec![]).unwrap(),
            true,
        ));
        let tool = TOOLS.iter().find(|t| t.name == "window_focus").unwrap();
        let session = holds::Session::default();
        let args = json!({"windowHandle":hex(hwnd)});
        let permit = Permit {
            expiry: jsonwebtoken::get_current_timestamp() + 60,
            screen: true,
        };
        assert!(
            tool.validate_local(
                json!({"windowHandle":hex(hwnd),"screenCaptureGranted":true})
                    .as_object()
                    .unwrap()
            )
            .is_err()
        );
        for (grant, mode, expected) in [
            (None, None, None),
            (Some(permit), Some("off"), None),
            (
                Some(Permit {
                    screen: false,
                    ..permit
                }),
                None,
                Some("window"),
            ),
            (Some(permit), Some("window"), Some("window")),
            (Some(permit), None, Some("screen")),
        ] {
            let mut params = args.clone();
            if let Some(m) = mode {
                params["autoScreenshot"] = json!(m);
            }
            tool.validate_local(params.as_object().unwrap()).unwrap();
            let reply = a
                .execute_granted(tool, params, session.owner(), grant)
                .await
                .unwrap();
            let f = &reply["feedback"];
            eprintln!(
                "expected={expected:?} backend={} status={} code={} width={} height={} ms={}",
                f["backend"], f["status"], f["code"], f["width"], f["height"], f["totalMs"]
            );
            assert_eq!(reply["pngBase64"].is_string(), expected.is_some());
            assert_eq!(f["mode"].as_str(), expected);
            if expected == Some("screen") {
                assert_eq!(f["backend"], "ScreenBitBlt");
                assert_eq!(f["captureMode"], "virtualScreen");
                assert_eq!(f["bounds"], bounds(virtual_screen(&monitors().unwrap())));
                let bytes = STANDARD
                    .decode(reply["pngBase64"].as_str().unwrap())
                    .unwrap();
                let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes))
                    .read_info()
                    .unwrap();
                let mut rgb = vec![0; decoder.output_buffer_size().unwrap()];
                decoder.next_frame(&mut rgb).unwrap();
                assert!(!black_frame(&rgb));
            }
        }
    }
    #[tokio::test]
    #[ignore = "requires consent to focus ChatGPT Desktop and sample its window in memory"]
    async fn desktop_compositor_probe() {
        use crate::tools::{Agent, TOOLS};
        enable_physical_coordinates();
        let id: u32 = std::env::var("AB_PROBE_PID").unwrap().parse().unwrap();
        let hwnd = handle(&std::env::var("AB_PROBE_HWND").unwrap()).unwrap();
        assert_eq!(pid(hwnd), id);
        assert!(processes().unwrap()[&id].eq_ignore_ascii_case("ChatGPT"));
        let mut affinity = u32::MAX;
        let checked = unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) };
        eprintln!("display affinity {:?} {affinity}", checked.is_ok());
        assert!(checked.is_ok() && affinity == 0);
        let agent = std::sync::Arc::new(Agent::new(
            crate::files::Workspaces::new(vec![]).unwrap(),
            true,
        ));
        let tool = TOOLS.iter().find(|t| t.name == "window_focus").unwrap();
        let args = json!({"windowHandle":hex(hwnd),"autoScreenshot":"window"});
        tool.validate_local(args.as_object().unwrap()).unwrap();
        let data = agent.execute(tool, args).await.unwrap();
        let f = &data["feedback"];
        eprintln!(
            "backend={} code={} ms={} size={}x{}",
            f["backend"], f["code"], f["totalMs"], f["width"], f["height"]
        );
        assert_eq!(f["status"], "captured");
        let bytes = STANDARD
            .decode(data["pngBase64"].as_str().unwrap())
            .unwrap();
        let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; decoder.output_buffer_size().unwrap()];
        decoder.next_frame(&mut pixels).unwrap();
        let black = pixels.chunks_exact(3).filter(|p| *p == [0, 0, 0]).count();
        eprintln!(
            "black={black}/{} range={:?}..{:?}",
            pixels.len() / 3,
            pixels.iter().min(),
            pixels.iter().max()
        );
        assert!(black < pixels.len() / 3);
    }
    #[test]
    fn only_pure_black_triggers_compositor() {
        assert!(black_frame(&[0; 300]));
        assert!(!black_frame(&[0, 0, 1]));
        assert!(!black_frame(&[8; 300]));
    }
    #[test]
    fn adaptive_noise_and_local_change() {
        let frame = || Frame {
            compositor: false,
            width: 128,
            height: 128,
            rgb: vec![0; 128 * 128 * 3],
            area: RECT::default(),
        };
        let a = frame();
        let mut b = frame();
        b.rgb.fill(23);
        assert!(!significant(&a, &b));
        for y in 2..10 {
            b.rgb[y * 384..y * 384 + 24].fill(255);
        }
        assert!(significant(&a, &b));
    }
    #[test]
    fn sheet_order() {
        let frames: Vec<_> = (1..=6)
            .map(|v| Frame {
                compositor: false,
                width: 1,
                height: 1,
                rgb: vec![v; 3],
                area: RECT::default(),
            })
            .collect();
        let (png, w, h) = compose(&frames).unwrap();
        assert_eq!((w, h), (2, 3));
        let mut decoder = png::Decoder::new(std::io::Cursor::new(png))
            .read_info()
            .unwrap();
        let mut out = [0; 18];
        decoder.next_frame(&mut out).unwrap();
        assert_eq!(
            out.chunks_exact(3).map(|px| px[0]).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5, 6]
        );
    }
}
#[cfg(test)]
pub(super) fn windows_fixture(window: &str, peer: &str, area: RECT) {
    use crate::tools::{Agent, TOOLS};
    use std::sync::Arc;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let a = Arc::new(Agent::new(
        crate::files::Workspaces::new(vec![]).unwrap(),
        true,
    ));
    let call = |name: &str, args: Value| {
        let tool = TOOLS.iter().find(|t| t.name == name).unwrap();
        tool.validate_local(args.as_object().unwrap()).unwrap();
        rt.block_on(a.execute(tool, args)).unwrap()
    };
    let mouse = json!({"expectedForegroundWindowHandle":window,"expectedProcessId":std::process::id(),
        "x":area.left+8,"y":(area.top+area.bottom)/2});
    let mut scroll = mouse.clone();
    scroll["direction"] = json!("down");
    let key = json!({"windowHandle":window,"controlType":"CheckBox","keys":"SPACE"});
    let typing = json!({"windowHandle":window,"controlType":"Edit","text":"Test"});
    let snap = json!({"windowHandle":window,"maxWidth":1280,"maxHeight":800});
    let off = call("window_screenshot", snap.clone());
    assert!(off["pngBase64"].is_string());
    let wrong_pid = json!({"expectedForegroundWindowHandle":window,"expectedProcessId":0,
        "x":area.left+8,"y":(area.top+area.bottom)/2,"autoScreenshot":"window"});
    let tool = TOOLS.iter().find(|t| t.name == "screen_click").unwrap();
    assert_eq!(
        rt.block_on(a.execute(tool, wrong_pid)).unwrap_err().code(),
        "WINDOW_GUARD_MISMATCH"
    );
    // An inactive window has no adaptive baseline. Focus must still succeed once.
    let skipped = call(
        "window_focus",
        json!({"windowHandle":peer,"autoScreenshot":"adaptive"}),
    );
    assert_eq!(skipped["isForeground"], true);
    assert_eq!(skipped["feedback"]["status"], "skipped");
    assert!(skipped.get("pngBase64").is_none());
    println!("CAPTURE guarded skip {}", skipped["feedback"]);
    let no_image = call(
        "window_focus",
        json!({"windowHandle":window,"autoScreenshot":"off"}),
    );
    assert!(no_image.get("feedback").is_none() && no_image.get("pngBase64").is_none());
    let mut hover = mouse.clone();
    hover["autoScreenshot"] = json!("off");
    let moved = call("mouse_move", hover.clone());
    assert_eq!(moved["moved"], true);
    assert_eq!(moved["clicked"], false);
    assert!(moved.get("pngBase64").is_none());
    hover["autoScreenshot"] = json!("window");
    assert!(call("mouse_move", hover)["pngBase64"].is_string());
    let frame = rect(handle(window).unwrap()).unwrap();
    let (x, y) = (frame.left + 75, frame.bottom - 10);
    for (name, args) in [
        (
            "window_focus",
            json!({"windowHandle":window,"autoScreenshot":"window"}),
        ),
        (
            "screen_drag",
            json!({"expectedForegroundWindowHandle":window,"startX":x,"startY":y,
            "endX":x+8,"endY":y,"durationMs":40,"autoScreenshot":"window"}),
        ),
        (
            "window_drag",
            json!({"windowHandle":window,"startX":83,"startY":y-frame.top,
            "endX":75,"endY":y-frame.top,"durationMs":40,"autoScreenshot":"window"}),
        ),
    ] {
        let data = call(name, args);
        assert_eq!(data["feedback"]["status"], "captured");
        assert!(data["pngBase64"].is_string());
        println!("CAPTURE {name} {}", data["feedback"]);
    }
    for (name, args) in [
        ("screen_click", mouse.clone()),
        ("ui_hotkey", key),
        ("screen_scroll", scroll.clone()),
        ("ui_type_text", typing),
    ] {
        for trial in 0..3 {
            let start = Instant::now();
            let no_capture = call(name, args.clone());
            assert!(no_capture.get("pngBase64").is_none() && no_capture.get("feedback").is_none());
            std::thread::sleep(Duration::from_millis(45));
            let separate = call("window_screenshot", snap.clone());
            let separate_ms = start.elapsed().as_millis();
            assert!(separate["pngBase64"].is_string());
            let mut combined = args.clone();
            combined["autoScreenshot"] = json!("window");
            let start = Instant::now();
            let data = call(name, combined);
            let combined_ms = start.elapsed().as_millis();
            assert_eq!(
                data["feedback"]["status"], "captured",
                "{}",
                data["feedback"]
            );
            let png = STANDARD
                .decode(data["pngBase64"].as_str().unwrap())
                .unwrap();
            assert!(png.starts_with(b"\x89PNG"));
            println!(
                "DEV_CAPTURE {}",
                json!({"tool":name,"trial":trial,"separateMs":separate_ms,"combinedMs":combined_ms,"afterInputMs":data["feedback"]["afterInputMs"],"bytes":png.len()})
            );
        }
    }
    let mut unchanged = scroll.clone();
    unchanged["autoScreenshot"] = json!("adaptive");
    let d = call("screen_scroll", unchanged);
    println!("ADAPTIVE {}", d["feedback"]);
    assert_eq!(d["feedback"]["status"], "unchanged");
    assert!(d.get("pngBase64").is_none());
    let mut changed = mouse.clone();
    changed["autoScreenshot"] = json!("adaptive");
    let d = call("screen_click", changed);
    println!("ADAPTIVE_CLICK {}", d["feedback"]);
    assert!(d["pngBase64"].is_string());
    let mut sheet = mouse;
    sheet["autoScreenshot"] = json!("sheet");
    let d = call("screen_click", sheet);
    println!("SHEET {}", d["feedback"]);
    assert_eq!(d["feedback"]["frames"], 6);
    assert!(d["pngBase64"].is_string());
}

#[cfg(test)]
pub(super) fn benchmark(window: &str, area: RECT) {
    use crate::tools::{Agent, TOOLS};
    use std::sync::Arc;
    use windows::Win32::{
        Foundation::FILETIME,
        System::{
            ProcessStatus::*,
            Threading::{GetCurrentProcess, GetProcessTimes},
        },
    };
    fn resources() -> (u64, usize, usize) {
        unsafe {
            let mut m = PROCESS_MEMORY_COUNTERS::default();
            GetProcessMemoryInfo(
                GetCurrentProcess(),
                &mut m,
                size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            )
            .unwrap();
            let mut ts = [FILETIME::default(); 4];
            GetProcessTimes(
                GetCurrentProcess(),
                &mut ts[0],
                &mut ts[1],
                &mut ts[2],
                &mut ts[3],
            )
            .unwrap();
            let ticks = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
            (
                (ticks(ts[2]) + ticks(ts[3])) / 10000,
                m.WorkingSetSize,
                m.PeakWorkingSetSize,
            )
        }
    }
    let mode = std::env::var("AGENTBRIDGE_BENCH_MODE").unwrap();
    let index = MODES.iter().position(|s| *s == mode).unwrap();
    assert!(!cache::path().exists());
    assert_eq!(selected(), Mode::Auto);
    save_mode(index).unwrap();
    assert_eq!(selected() as usize, index);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let agent = Arc::new(Agent::new(
        crate::files::Workspaces::new(vec![]).unwrap(),
        true,
    ));
    let session = holds::Session::default();
    let call = |name: &str, args: Value| {
        let tool = TOOLS.iter().find(|t| t.name == name).unwrap();
        tool.validate_local(args.as_object().unwrap()).unwrap();
        rt.block_on(agent.execute_granted(
            tool,
            args,
            session.owner(),
            Some(Permit {
                expiry: u64::MAX,
                screen: true,
            }),
        ))
        .unwrap()
    };
    let mouse = json!({"expectedForegroundWindowHandle":window,"expectedProcessId":std::process::id(),"x":area.left+8,"y":(area.top+area.bottom)/2});
    let mut explicit = mouse.clone();
    explicit["autoScreenshot"] = json!("off");
    assert!(
        call("screen_click", explicit.clone())
            .get("pngBase64")
            .is_none()
    );
    let mut one = mouse.clone();
    one["autoScreenshot"] = json!("window");
    assert!(call("screen_click", one)["pngBase64"].is_string());
    let snap = json!({"windowHandle":window,"maxWidth":1280,"maxHeight":800});
    let manual = index == 0;
    let mut latencies = vec![];
    let mut hashes = vec![];
    let mut backends = std::collections::BTreeMap::new();
    let (cpu, ws, _) = resources();
    let clock = Instant::now();
    let utc_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    };
    let start_ms = utc_ms();
    for trial in 0..12 {
        let then = Instant::now();
        let reply = call("screen_click", mouse.clone());
        let data = if manual {
            assert!(reply.get("pngBase64").is_none() && reply.get("feedback").is_none());
            std::thread::sleep(Duration::from_millis(45));
            call("window_screenshot", snap.clone())
        } else {
            reply
        };
        let elapsed = then.elapsed().as_millis();
        let meta = if manual { &data } else { &data["feedback"] };
        let backend = meta["backend"].as_str().unwrap_or("manual");
        assert_eq!(meta["width"], 960);
        assert_eq!(meta["height"], 540);
        assert!(data["pngBase64"].is_string());
        let hash = meta["sha256"].as_str().unwrap().to_owned();
        assert_ne!(hashes.last(), Some(&hash), "stale checkbox frame");
        hashes.push(hash);
        *backends.entry(backend.to_owned()).or_insert(0) += 1;
        latencies.push(elapsed);
        println!("SAMPLE {mode} {trial} {elapsed} {backend}");
        std::thread::sleep(Duration::from_millis(550).saturating_sub(then.elapsed()));
    }
    let (end_cpu, end_ws, peak) = resources();
    let elapsed = clock.elapsed().as_millis();
    let stats = agent.capture.stats();
    latencies.sort();
    println!(
        "BENCH {}",
        json!({"mode":mode,"startMs":start_ms,"endMs":utc_ms(),
        "medianMs":(latencies[5]+latencies[6])as f64/2.0,"maxMs":latencies[11],"calls":if manual{24}else{12},
        "cpuMs":end_cpu-cpu,"cpuOneCorePct":(end_cpu-cpu)as f64*100.0/elapsed as f64,
        "startWS":ws,"endWS":end_ws,"peakWS":peak,"backends":backends,"cache":stats})
    );
    if index == 2 {
        assert!(stats.0 && stats.1 > 1);
        assert!(stats.4 <= 1280 * 800 * 3);
        std::thread::sleep(Duration::from_millis(5200));
        assert!(!agent.capture.stats().0);
        assert_eq!(agent.capture.stats().4, 0);
        let _ = call("screen_click", mouse.clone());
        assert!(agent.capture.stats().0);
        session.cancel();
        assert!(wait_until(Duration::from_secs(2), || !agent
            .capture
            .stats()
            .0));
        let _ = call("screen_click", mouse.clone());
        assert!(call("screen_click", explicit).get("pngBase64").is_none());
        assert!(!agent.capture.stats().0);
        let _ = call("screen_click", mouse);
        save_mode(0).unwrap();
        assert!(wait_until(Duration::from_secs(2), || !agent
            .capture
            .stats()
            .0));
        println!("PASS idle, disconnect, explicit off and mode switch stop the cache");
    } else {
        assert!(!stats.0)
    }
}
