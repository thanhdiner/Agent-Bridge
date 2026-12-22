use super::*;
use std::{
    fs,
    io::Write,
    sync::{Arc, Condvar, Mutex},
    thread,
};
#[path = "desktop_gpu.rs"]
mod gpu;

pub const MODES: [&str; 3] = ["Manual", "Auto", "Realtime Cache"];
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Manual,
    Auto,
    Realtime,
}
pub(super) fn path() -> std::path::PathBuf {
    crate::control_center::rust_data().join("capture-mode.txt")
}
pub fn selected() -> Mode {
    match fs::read_to_string(path()) {
        Ok(s) => match s.trim() {
            "Auto" => Mode::Auto,
            "Realtime Cache" => Mode::Realtime,
            _ => Mode::Manual,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Mode::Auto,
        Err(_) => Mode::Manual,
    }
}
pub fn save_mode(index: usize) -> anyhow::Result<()> {
    let name = MODES
        .get(index)
        .ok_or_else(|| anyhow::anyhow!("Invalid capture mode"))?;
    let path = path();
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(name.as_bytes())?;
    file.persist(path)?;
    Ok(())
}
const IDLE: Duration = Duration::from_secs(5);
const PERIOD: Duration = Duration::from_millis(100);
const TIMEOUT: Duration = Duration::from_millis(90);
const SETTLE: Duration = Duration::from_millis(18);
#[derive(Default)]
pub(crate) struct Cache(Mutex<Option<Slot>>);
struct Slot {
    key: Arc<Key>,
    state: Arc<Shared>,
    thread: Option<thread::JoinHandle<()>>,
}
struct Key {
    hwnd: usize,
    identity: (u32, u32),
    caption: Option<String>,
    owner: holds::Owner,
    expiry: u64,
}
impl Key {
    fn matches(&self, t: &Target<'_>) -> bool {
        self.hwnd == t.hwnd.0 as usize
            && self.identity == t.identity
            && self.owner.same(t.owner)
            && self.caption == t.caption
            && self.expiry == t.expiry
    }
}
struct Sample {
    started: Instant,
    frame: Frame,
    backend: &'static str,
}
struct State {
    stop: bool,
    last_input: Instant,
    latest: Option<Sample>,
    frames: u64,
    gpu_frames: u64,
    interval: Duration,
}
struct Shared(Mutex<State>, Condvar);
impl Drop for Slot {
    fn drop(&mut self) {
        {
            let mut state = self.state.0.lock().unwrap();
            state.stop = true;
            state.latest = None;
            self.state.1.notify_all();
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}
impl Cache {
    pub(crate) fn stop(&self) {
        self.0.lock().unwrap().take();
    }
    pub(super) fn retain(&self, t: &Target<'_>) {
        drop(self.matching_slot(t));
    }
    fn matching_slot(&self, t: &Target<'_>) -> std::sync::MutexGuard<'_, Option<Slot>> {
        let mut slot = self.0.lock().unwrap();
        if slot.as_ref().is_some_and(|s| {
            !s.key.matches(t)
                || s.state.0.lock().unwrap().stop
                || s.thread.as_ref().is_none_or(|h| h.is_finished())
        }) {
            slot.take();
        }
        slot
    }
    pub(super) fn fresh(&self, t: &Target<'_>, start: Instant) -> Option<(Frame, &'static str)> {
        t.check().ok()?;
        let mut slot = self.matching_slot(t);
        if slot.is_none() {
            let key = Arc::new(Key {
                hwnd: t.hwnd.0 as usize,
                identity: t.identity,
                owner: t.owner.clone(),
                caption: t.caption.clone(),
                expiry: t.expiry,
            });
            let state = Arc::new(Shared(
                Mutex::new(State {
                    stop: false,
                    last_input: start,
                    latest: None,
                    frames: 0,
                    gpu_frames: 0,
                    interval: PERIOD,
                }),
                Condvar::new(),
            ));
            let (k, s) = (key.clone(), state.clone());
            let worker = thread::Builder::new()
                .name("window-cache".into())
                .spawn(move || {
                    run(&k, &s);
                    let mut st = s.0.lock().unwrap();
                    st.latest = None;
                    st.stop = true;
                    s.1.notify_all();
                })
                .ok()?;
            *slot = Some(Slot {
                key,
                state,
                thread: Some(worker),
            });
        }
        let feed = &slot.as_ref()?.state;
        let mut st = feed.0.lock().unwrap();
        st.last_input = start;
        feed.1.notify_all();
        loop {
            if st.stop || start.elapsed() >= TIMEOUT {
                return None;
            }
            if let Some(sample) = st.latest.take()
                && fresh(sample.started, start, Instant::now())
            {
                if t.check().ok()? != sample.frame.area {
                    return None;
                }
                return Some((sample.frame, sample.backend));
            }
            st = feed
                .1
                .wait_timeout(st, TIMEOUT.saturating_sub(start.elapsed()))
                .unwrap()
                .0;
        }
    }
    #[cfg(test)]
    pub(super) fn stats(&self) -> (bool, u64, u64, u128, usize) {
        let slot = self.0.lock().unwrap();
        if let Some(s) = slot.as_ref() {
            let st = s.state.0.lock().unwrap();
            return (
                !st.stop,
                st.frames,
                st.gpu_frames,
                st.interval.as_millis(),
                st.latest.as_ref().map_or(0, |f| f.frame.rgb.len()),
            );
        }
        (false, 0, 0, 0, 0)
    }
}
fn fresh(at: Instant, action: Instant, now: Instant) -> bool {
    at > action && at <= now && now.duration_since(at) <= TIMEOUT
}
fn pace(previous: Duration, changed: bool, cost: Duration) -> Duration {
    // Limit the steady-state worker duty cycle to about 10%, capped at one second.
    let target = if changed { PERIOD } else { previous * 2 };
    target.max(cost * 10).clamp(PERIOD, Duration::from_secs(1))
}
fn run(key: &Key, feed: &Shared) {
    enable_physical_coordinates();
    let t = Target {
        hwnd: HWND(key.hwnd as _),
        identity: key.identity,
        owner: &key.owner,
        caption: key.caption.clone(),
        expiry: key.expiry,
    };
    let mut last = None;
    let mut previous = Vec::new();
    let mut gpu = None;
    let mut attempted = false;
    loop {
        let mut st = feed.0.lock().unwrap();
        if st.stop || st.last_input.elapsed() >= IDLE || !key.owner.live() {
            break;
        }
        let need = last.is_none_or(|at| at < st.last_input + SETTLE);
        let due = if need {
            (st.last_input + SETTLE).max(last.map_or(st.last_input, |at| at + PERIOD))
        } else {
            last.unwrap() + st.interval
        };
        let delay = due.saturating_duration_since(Instant::now());
        if !delay.is_zero() {
            drop(feed.1.wait_timeout(st, delay.min(PERIOD)).unwrap());
            if selected() != Mode::Realtime || t.check().is_err() {
                break;
            }
            continue;
        }
        let requested = st.last_input;
        drop(st);
        if selected() != Mode::Realtime {
            break;
        }
        let Ok(area) = t.check() else { break };
        // Prime with GDI so D3D initialization cannot hold up the first reply.
        if !attempted && last.is_some() {
            attempted = true;
            gpu = gpu::Capture::open(t.hwnd, area);
            #[cfg(test)]
            eprintln!("WGC hardware session started={}", gpu.is_some());
            if t.check().ok() != Some(area) || feed.0.lock().unwrap().stop {
                break;
            }
        }
        let begin = Instant::now();
        let mut shot = gpu.as_mut().and_then(|g| g.read(area));
        if need && let Some(g) = gpu.as_ref() {
            // Drain an old compositor frame and allow the next presentation to arrive.
            while !shot
                .as_ref()
                .is_some_and(|(at, _)| fresh(*at, requested, Instant::now()))
                && requested.elapsed() < Duration::from_millis(40)
            {
                thread::sleep(Duration::from_millis(2));
                shot = g.read(area);
            }
        }
        let (sample, changed) = if let Some((time, frame)) = shot
            && (!need || fresh(time, requested, Instant::now()))
        {
            (
                Sample {
                    started: time,
                    frame,
                    backend: "WGC-D3D11",
                },
                true,
            )
        } else if gpu.is_some() && !need {
            // Static composited windows may not produce another frame.
            let mut st = feed.0.lock().unwrap();
            st.interval = pace(st.interval, false, begin.elapsed());
            last = Some(begin);
            if let Some(g) = gpu.as_ref() {
                g.set_period(st.interval);
            }
            continue;
        } else {
            let started = Instant::now();
            let Ok(frame) = t.frame(1280, 800, false) else {
                break;
            };
            (
                Sample {
                    started,
                    frame,
                    backend: "GDI-cache",
                },
                false,
            )
        };
        if black_frame(&sample.frame.rgb) || t.check().ok() != Some(sample.frame.area) {
            break;
        }
        // Small luminance-independent sample for pacing only, never used as an image.
        let step = (sample.frame.rgb.len() / 3072).max(1);
        let signature: Vec<_> = sample.frame.rgb.iter().step_by(step).copied().collect();
        let motion = signature != previous;
        previous = signature;
        last = Some(begin);
        st = feed.0.lock().unwrap();
        if st.stop || st.last_input.elapsed() >= IDLE {
            break;
        }
        st.interval = pace(st.interval, motion || need, begin.elapsed());
        if let Some(g) = gpu.as_ref() {
            g.set_period(st.interval);
        }
        st.frames += 1;
        st.gpu_frames += u64::from(changed);
        st.latest = Some(sample);
        feed.1.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_and_rate_limits() {
        let start = Instant::now();
        assert!(!fresh(start, start, start + SETTLE));
        assert!(!fresh(
            start + SETTLE,
            start,
            start + SETTLE + TIMEOUT + PERIOD
        ));
        assert!(fresh(start + SETTLE, start, start + SETTLE));
        let mut d = PERIOD;
        for _ in 0..10 {
            d = pace(d, false, Duration::ZERO)
        }
        assert_eq!(d, Duration::from_secs(1));
        assert_eq!(pace(d, true, Duration::ZERO), PERIOD);
        assert_eq!(
            pace(PERIOD, true, Duration::from_millis(45)),
            Duration::from_millis(450)
        );
    }
}
