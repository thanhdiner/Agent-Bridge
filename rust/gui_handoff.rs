use std::{
    fs::{self, File},
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, sync_channel},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions},
    sync::oneshot,
    time::timeout,
};
use windows::{
    Win32::{
        Foundation::{HANDLE, HLOCAL, LocalFree},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            },
            GetTokenInformation, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_GROUPS,
            TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
            TokenLogonSid,
        },
        System::{
            Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId},
            Threading::{
                GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
    },
    core::{PCWSTR, PWSTR},
};

const MAX_ORIGIN: usize = 512;
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(12);
const IO_TIMEOUT: Duration = Duration::from_millis(750);
const ACCEPTED: u8 = 1;
const REJECTED: u8 = 2;

#[derive(PartialEq, Eq)]
struct Identity {
    logon: String,
    integrity: String,
}

impl Identity {
    fn read(process: HANDLE) -> Result<Self> {
        let mut handle = HANDLE::default();
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut handle)? };
        let token = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        let logon = token_info(&token, TokenLogonSid, |data| unsafe {
            let groups = &*data.cast::<TOKEN_GROUPS>();
            ensure!(groups.GroupCount == 1, "Expected a Windows logon SID");
            sid_string(groups.Groups[0].Sid)
        })?;
        let integrity = token_info(&token, TokenIntegrityLevel, |data| unsafe {
            sid_string((*data.cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid)
        })?;
        Ok(Self { logon, integrity })
    }

    fn verify_peer(&self, pipe: HANDLE, server_end: bool) -> Result<()> {
        let mut pid = 0;
        unsafe {
            if server_end {
                GetNamedPipeClientProcessId(pipe, &mut pid)?;
            } else {
                GetNamedPipeServerProcessId(pipe, &mut pid)?;
            }
        }
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)? };
        let process = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        ensure!(
            *self == Self::read(HANDLE(process.as_raw_handle()))?,
            "Shared host handoff requires the same Windows logon and integrity level"
        );
        Ok(())
    }
}

fn token_info<T>(
    token: &OwnedHandle,
    class: TOKEN_INFORMATION_CLASS,
    read: impl FnOnce(*const usize) -> Result<T>,
) -> Result<T> {
    let mut length = 0;
    let token = HANDLE(token.as_raw_handle());
    let _ = unsafe { GetTokenInformation(token, class, None, 0, &mut length) };
    ensure!(length > 0, "Cannot size Windows token information");
    let mut storage = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];
    unsafe {
        GetTokenInformation(
            token,
            class,
            Some(storage.as_mut_ptr().cast()),
            length,
            &mut length,
        )?
    };
    read(storage.as_ptr())
}

fn sid_string(sid: PSID) -> Result<String> {
    let mut text = PWSTR::null();
    unsafe { ConvertSidToStringSidW(sid, &mut text)? };
    let result = unsafe { text.to_string() };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
    }
    Ok(result?)
}

pub struct Handoff {
    lock_path: PathBuf,
    pipe: String,
    identity: Identity,
}

pub enum Launch {
    Owner(File),
    Forwarded,
    Existing,
}

pub struct Request {
    pub origin: url::Url,
    pub reply: oneshot::Sender<bool>,
}

pub struct HostActivation<T> {
    active: Option<(url::Url, T)>,
    retry_at: Option<Instant>,
}

impl<T> Default for HostActivation<T> {
    fn default() -> Self {
        Self {
            active: None,
            retry_at: None,
        }
    }
}

impl<T> HostActivation<T> {
    pub fn activate(
        &mut self,
        origin: url::Url,
        start: impl FnOnce(&url::Url) -> Result<T>,
    ) -> Result<bool> {
        if let Some((current, _)) = &self.active {
            ensure!(
                current == &origin,
                "Shared Gateway is already supervised for a different origin"
            );
            return Ok(false);
        }
        ensure!(
            self.retry_at
                .is_none_or(|deadline| Instant::now() >= deadline),
            "Shared host startup is cooling down after a configuration error"
        );
        match start(&origin) {
            Ok(host) => {
                self.active = Some((origin, host));
                self.retry_at = None;
                Ok(true)
            }
            Err(error) => {
                self.retry_at = Some(Instant::now() + Duration::from_secs(2));
                Err(error)
            }
        }
    }

    pub fn host_mut(&mut self) -> Option<&mut T> {
        self.active.as_mut().map(|(_, host)| host)
    }
}

pub struct Listener {
    pub requests: Receiver<Request>,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn origin(value: &str) -> Result<url::Url> {
    ensure!(
        value.len() <= MAX_ORIGIN,
        "Shared Gateway origin is too long"
    );
    let origin = crate::shared_auth::https_origin(value)?;
    ensure!(
        origin.path() == "/" && origin.as_str().len() <= MAX_ORIGIN,
        "Shared Gateway address must be an HTTPS origin"
    );
    Ok(origin)
}

impl Handoff {
    pub fn new(lock_path: &Path) -> Result<Self> {
        let identity = Identity::read(unsafe { GetCurrentProcess() })?;
        let directory = lock_path.parent().context("Missing GUI lock directory")?;
        fs::create_dir_all(directory)?;
        let lock_path = fs::canonicalize(directory)?
            .join(lock_path.file_name().context("Missing GUI lock filename")?);
        let key = Sha256::digest(
            format!(
                "{}|{}|{}",
                identity.logon,
                identity.integrity,
                lock_path.display()
            )
            .as_bytes(),
        );
        Ok(Self {
            lock_path,
            pipe: format!(r"\\.\pipe\AgentBridge-Rust-ControlCenter-{key:x}"),
            identity,
        })
    }

    pub fn launch(&self, requested: Option<&url::Url>) -> Result<Launch> {
        self.launch_with_timeout(requested, HANDOFF_TIMEOUT)
    }

    fn launch_with_timeout(&self, requested: Option<&url::Url>, wait: Duration) -> Result<Launch> {
        if let Some(lock) = crate::lifecycle::try_lock(&self.lock_path)? {
            return Ok(Launch::Owner(lock));
        }
        let Some(origin) = requested else {
            return Ok(Launch::Existing);
        };
        thread::scope(|scope| {
            thread::Builder::new()
                .name("agentbridge-gui-request".into())
                .spawn_scoped(scope, || self.wait_for_owner(origin, wait))?
                .join()
                .map_err(|_| anyhow::anyhow!("GUI handoff worker stopped unexpectedly"))?
        })
    }

    fn wait_for_owner(&self, origin: &url::Url, wait: Duration) -> Result<Launch> {
        let deadline = Instant::now() + wait;
        let mut backoff =
            crate::lifecycle::Backoff::new(Duration::from_millis(40), Duration::from_millis(350));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !remaining.is_zero(),
                "Timed out waiting for the running GUI to accept Shared host startup"
            );
            let result = runtime
                .block_on(async { timeout(IO_TIMEOUT.min(remaining), self.forward(origin)).await });
            match result {
                Ok(Ok(ACCEPTED)) => return Ok(Launch::Forwarded),
                Ok(Ok(REJECTED)) => bail!(
                    "The running GUI declined Shared host startup. Check its status and settings."
                ),
                Ok(Ok(_)) => bail!("Invalid Shared host handoff acknowledgement"),
                Ok(Err(error)) if !retryable(&error) => return Err(error),
                _ => {}
            }
            if let Some(lock) = crate::lifecycle::try_lock(&self.lock_path)? {
                return Ok(Launch::Owner(lock));
            }
            thread::sleep(
                backoff
                    .failure()
                    .min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }

    async fn forward(&self, origin: &url::Url) -> Result<u8> {
        let mut pipe = ClientOptions::new().open(&self.pipe)?;
        self.identity
            .verify_peer(HANDLE(pipe.as_raw_handle()), false)?;
        pipe.write_u16(origin.as_str().len().try_into()?).await?;
        pipe.write_all(origin.as_str().as_bytes()).await?;
        let reply = pipe.read_u8().await?;
        // Let the server disconnect only after this end has read the reply.
        let _ = pipe.write_u8(0).await;
        Ok(reply)
    }

    pub fn listen(self, wake: impl Fn() -> bool + Send + 'static) -> Result<Listener> {
        let (send, requests) = sync_channel(1);
        let (stop, mut stopped) = oneshot::channel();
        let (startup, initialized) = sync_channel(1);
        let worker = thread::Builder::new()
            .name("agentbridge-gui-handoff".into())
            .spawn(move || {
                let run = || -> Result<_> {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    let pipe = runtime.block_on(async {
                        let deadline = Instant::now() + IO_TIMEOUT * 2;
                        loop {
                            match self.server() {
                                Ok(pipe) => break Ok(pipe),
                                // A client may briefly retain the old pipe while its GUI exits.
                                Err(error)
                                    if Instant::now() < deadline
                                        && error.downcast_ref::<io::Error>().is_some_and(
                                            |error| matches!(error.raw_os_error(), Some(5 | 231)),
                                        ) =>
                                {
                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                }
                                Err(error) => break Err(error),
                            }
                        }
                    })?;
                    Ok((runtime, pipe))
                };
                let (runtime, mut pipe) = match run() {
                    Ok(pair) => pair,
                    Err(error) => {
                        let _ = startup.send(Err(error));
                        return;
                    }
                };
                if startup.send(Ok(())).is_err() {
                    return;
                }
                runtime.block_on(async {
                    loop {
                        tokio::select! {
                            _ = &mut stopped => break,
                            connection = pipe.connect() => if connection.is_err() { break },
                        }
                        let request = async {
                            self.identity
                                .verify_peer(HANDLE(pipe.as_raw_handle()), true)?;
                            let length = pipe.read_u16().await? as usize;
                            ensure!(
                                (1..=MAX_ORIGIN).contains(&length),
                                "Invalid Shared host handoff length"
                            );
                            let mut data = vec![0; length];
                            pipe.read_exact(&mut data).await?;
                            let origin = origin(std::str::from_utf8(&data)?)?;
                            let (reply, response) = oneshot::channel();
                            send.try_send(Request { origin, reply })
                                .context("GUI handoff is busy")?;
                            ensure!(wake(), "GUI is exiting");
                            let reply = if response.await? { ACCEPTED } else { REJECTED };
                            pipe.write_u8(reply).await?;
                            let _ = pipe.read_u8().await?;
                            Ok::<_, anyhow::Error>(())
                        };
                        tokio::select! {
                            _ = &mut stopped => break,
                            _ = timeout(IO_TIMEOUT, request) => {},
                        }
                        if let Err(error) = pipe.disconnect()
                            && error.raw_os_error() != Some(233)
                        {
                            break;
                        }
                    }
                });
            })?;
        initialized
            .recv()
            .context("Starting GUI handoff listener")??;
        Ok(Listener {
            requests,
            stop: Some(stop),
            worker: Some(worker),
        })
    }

    fn server(&self) -> Result<NamedPipeServer> {
        // The logon SID is unique to this Windows sign-in session. The
        // mandatory label prevents a lower integrity client from writing.
        let sddl: Vec<u16> = format!(
            "D:P(A;;GA;;;{})S:(ML;;NW;;;{})",
            self.identity.logon, self.identity.integrity
        )
        .encode_utf16()
        .chain([0])
        .collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                1,
                &mut descriptor,
                None,
            )?
        };
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            ..Default::default()
        };
        let result = unsafe {
            ServerOptions::new()
                .first_pipe_instance(true)
                .max_instances(1)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(
                    &self.pipe,
                    (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
                )
        };
        unsafe {
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        }
        Ok(result?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_owner_times_out_without_second_owner_and_can_release_on_exit() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("owner.lock");
        let handoff = Handoff::new(&path)?;
        let Launch::Owner(owner) = handoff.launch(None)? else {
            bail!("Fixture could not acquire ownership");
        };
        let listener = handoff.listen(|| true)?;
        let requester = Handoff::new(&path)?;
        let requested = origin("https://handoff.example.test")?;
        let failure = requester
            .launch_with_timeout(Some(&requested), Duration::from_millis(400))
            .err()
            .context("Stalled owner must time out")?;
        assert!(failure.to_string().contains("Timed out"));
        let expired = listener.requests.try_recv()?;
        drop(listener);
        assert!(expired.reply.is_closed());
        assert!(matches!(requester.launch(None)?, Launch::Existing));
        drop(owner);
        assert!(matches!(
            requester.launch(Some(&requested))?,
            Launch::Owner(_)
        ));
        Ok(())
    }

    #[test]
    fn configuration_failure_cools_down_and_corrected_settings_can_be_retried() -> Result<()> {
        let requested = origin("https://handoff.example.test")?;
        let mut host = HostActivation::default();
        assert!(
            host.activate(requested.clone(), |_| -> Result<u8> {
                bail!("Fixture config missing")
            })
            .is_err()
        );
        assert!(
            host.activate(requested.clone(), |_| panic!(
                "Should not try during cooldown"
            ))
            .is_err()
        );
        host.retry_at = Some(Instant::now());
        assert!(host.activate(requested.clone(), |_| Ok(1))?);
        assert!(!host.activate(requested, |_| panic!(
            "Should not reprovision the same origin"
        ))?);
        assert!(
            host.activate(origin("https://other.example.test")?, |_| panic!(
                "Should not change active host"
            ))
            .is_err()
        );
        assert_eq!(host.host_mut().copied(), Some(1));
        Ok(())
    }
}

fn retryable(error: &anyhow::Error) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|error| {
        matches!(error.raw_os_error(), Some(2 | 109 | 231 | 232 | 233))
            || matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
            )
    }) || error
        .downcast_ref::<windows::core::Error>()
        .is_some_and(|error| matches!(error.code().0 as u32, 0x80070057 | 0x800700e9 | 0x80070490))
}
