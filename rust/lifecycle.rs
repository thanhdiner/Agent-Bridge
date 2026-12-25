use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub const PARENT_PIPE_ENV: &str = "AGENTBRIDGE_GUI_PARENT_PIPE";

pub async fn parent_closed() -> io::Result<()> {
    if std::env::var_os(PARENT_PIPE_ENV).is_none() {
        return std::future::pending().await;
    }
    let (closed, receiver) = tokio::sync::oneshot::channel();
    // A blocking stdio read on Tokio's blocking pool would keep the runtime
    // alive during normal shutdown while the GUI still owns the write end.
    std::thread::Builder::new()
        .name("agentbridge-parent".into())
        .spawn(move || {
            let _ = io::stdin().read(&mut [0]);
            let _ = closed.send(());
        })?;
    receiver.await.map_err(io::Error::other)
}

/// The kernel releases the exclusive handle on either normal or abnormal exit.
/// The file itself is deliberately kept so concurrent openers use the same path.
pub fn try_lock(path: &Path) -> io::Result<Option<File>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(path)
    {
        Ok(handle) => Ok(Some(handle)),
        Err(error) if matches!(error.raw_os_error(), Some(32 | 33)) => Ok(None),
        Err(error) => Err(error),
    }
}

pub struct Backoff {
    initial: Duration,
    ceiling: Duration,
    next: Duration,
}

impl Backoff {
    pub fn new(initial: Duration, ceiling: Duration) -> Self {
        Self {
            initial,
            ceiling,
            next: initial,
        }
    }

    pub fn reset(&mut self) {
        self.next = self.initial;
    }

    pub fn failure(&mut self) -> Duration {
        let upper = self.next.as_millis() as u64;
        self.next = (self.next * 2).min(self.ceiling);
        Duration::from_millis(rand::random_range(upper.div_ceil(2)..=upper))
    }
}

pub struct RestartPolicy {
    backoff: Backoff,
    next_attempt: Instant,
}

impl RestartPolicy {
    pub fn new(now: Instant) -> Self {
        Self {
            backoff: Backoff::new(Duration::from_secs(10), Duration::from_secs(300)),
            next_attempt: now,
        }
    }

    pub fn ready(&self, now: Instant) -> bool {
        now >= self.next_attempt
    }

    pub fn failed(&mut self, now: Instant, uptime: Duration) -> Duration {
        if uptime >= Duration::from_secs(120) {
            self.backoff.reset();
        }
        let delay = self.backoff.failure();
        self.next_attempt = now + delay;
        delay
    }
}

const LOG_LIMIT: u64 = 4 * 1024 * 1024;

pub struct BoundedLog {
    path: PathBuf,
    previous: PathBuf,
    file: Option<File>,
    len: u64,
    limit: u64,
    rotate_at: Option<std::time::Instant>,
}

impl BoundedLog {
    pub fn open(path: PathBuf) -> io::Result<Self> {
        Self::with_limit(path, LOG_LIMIT)
    }

    fn with_limit(path: PathBuf, limit: u64) -> io::Result<Self> {
        let mut archive = path.as_os_str().to_owned();
        archive.push(".1");
        let mut log = Self {
            path,
            previous: archive.into(),
            file: None,
            len: 0,
            limit,
            rotate_at: (std::env::var("AGENTBRIDGE_RETENTION").as_deref()==Ok("1"))
                .then(||std::time::Instant::now()+Duration::from_secs(86400)),
        };
        log.open_current()?;
        Ok(log)
    }

    fn open_current(&mut self) -> io::Result<()> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.len = file.metadata()?.len();
        self.file = Some(file);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file.take();
        // Bound the retained tail even when upgrading from a much larger log.
        let mut history = File::open(&self.path)?;
        use std::io::{Seek, SeekFrom};
        history.seek(SeekFrom::Start(self.len.saturating_sub(self.limit)))?;
        io::copy(
            &mut history.take(self.limit),
            &mut File::create(&self.previous)?,
        )?;
        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        self.open_current()
    }

    fn append(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            if self.file.is_none() {
                self.open_current()?;
            }
            if self.len >= self.limit || (self.len>0 && self.rotate_at.is_some_and(|end| std::time::Instant::now()>=end)) {
                if self.rotate_at.is_some(){ self.rotate_at=Some(std::time::Instant::now()+Duration::from_secs(86400)); }
                self.rotate()?;
            }
            let size = bytes.len().min((self.limit - self.len) as usize);
            self.file
                .as_mut()
                .expect("open log")
                .write_all(&bytes[..size])?;
            self.len += size as u64;
            bytes = &bytes[size..];
        }
        Ok(())
    }

    /// Each managed child has at most two drain threads, one per pipe.
    pub fn drain(
        log: Arc<Mutex<Self>>,
        mut input: impl Read + Send + 'static,
    ) -> io::Result<std::thread::JoinHandle<()>> {
        std::thread::Builder::new()
            .name("agentbridge-log".into())
            .spawn(move || {
                let mut buffer = [0; 8192];
                let mut writing = true;
                while let Ok(count) = input.read(&mut buffer) {
                    if count == 0 {
                        break;
                    }
                    if writing && let Err(error) = log.lock().unwrap().append(&buffer[..count]) {
                        eprintln!("Writing managed process log: {error}");
                        // Keep draining so a disk failure cannot block the child.
                        writing = false;
                    }
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_starters_have_one_owner_and_can_recover_after_release() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("gui.lock");
        let start = std::sync::Barrier::new(12);
        let finish = std::sync::Barrier::new(12);
        let count = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..12 {
                scope.spawn(|| {
                    start.wait();
                    let lock = try_lock(&path).unwrap();
                    if lock.is_some() {
                        count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    finish.wait();
                    drop(lock);
                });
            }
        });
        assert_eq!(count.into_inner(), 1);
        assert!(try_lock(&path).unwrap().is_some());
    }

    #[test]
    fn repeated_crashes_back_off_and_a_stable_run_resets_delay() {
        let mut now = Instant::now();
        let mut policy = RestartPolicy::new(now);
        for max in [10, 20, 40, 80, 160, 300, 300, 300] {
            assert!(policy.ready(now));
            let delay = policy.failed(now, Duration::ZERO);
            assert!((Duration::from_secs(max / 2)..=Duration::from_secs(max)).contains(&delay));
            assert!(!policy.ready(now));
            now += delay;
        }
        let recovered = policy.failed(now, Duration::from_secs(120));
        assert!((Duration::from_secs(5)..=Duration::from_secs(10)).contains(&recovered));
    }

    #[test]
    fn efficiency_rotate_by_time(){
        let d=tempfile::tempdir().unwrap();
        let mut log=BoundedLog::with_limit(d.path().join("timer.log"),1024).unwrap();
        log.append(b"old").unwrap();
        log.rotate_at=Some(std::time::Instant::now());
        log.append(b"new").unwrap();
        assert_eq!(std::fs::read(&log.previous).unwrap(),b"old");
        assert_eq!(std::fs::read(&log.path).unwrap(),b"new");
    }
    #[test]
    fn continuous_output_and_legacy_files_are_bounded() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("gateway.log");
        fs::write(&path, vec![b'a'; 1024]).unwrap();
        let mut log = BoundedLog::with_limit(path.clone(), 16).unwrap();
        for i in 0..100 {
            log.append(&[b'0' + i % 10; 13]).unwrap();
            assert!(path.metadata().unwrap().len() <= 16);
            assert!(log.previous.metadata().unwrap().len() <= 16);
        }
        assert!(fs::read(&path).unwrap().ends_with(b"9"));
    }
}
