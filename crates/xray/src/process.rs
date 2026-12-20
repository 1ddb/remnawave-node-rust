use std::io::Result as IoResult;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rw_core::version::{read_core_version, CoreVersion};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

pub const CORE_LINK: &str = "/usr/local/bin/rw-core";
pub const XRAY_LOG_FILE: &str = "/var/log/xray/current";
const STOP_GRACE_PERIOD: Duration = Duration::from_secs(3);

#[derive(Debug, Error)]
pub enum ProcessError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to spawn xray: {0}")]
    Spawn(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessEvent {
    Down,
    Up { pid: u32, generation: u64 },
}

#[derive(Debug, Clone)]
pub struct ProcessStatus {
    pub up: bool,
    pub pid: Option<u32>,
    pub raw: String,
}

struct State {
    child: Option<Child>,
    log_tasks: Vec<JoinHandle<()>>,
    restart_count: u32,
    monitor_running: bool,
    generation: u64,
}

#[derive(Clone)]
pub struct XrayProcess {
    core_link: String,
    log_path: PathBuf,
    log_limit: u64,
    log_archives: usize,
    config_arg: String,
    state: Arc<Mutex<State>>,
    stopping: Arc<AtomicBool>,
    events: watch::Sender<ProcessEvent>,
}

impl XrayProcess {
    pub fn new(
        core_link: impl Into<String>,
        log_path: impl Into<PathBuf>,
        log_limit: u64,
        log_archives: usize,
        xtls_api_socket_path: &str,
        internal_socket_path: &str,
        internal_token: &str,
    ) -> Self {
        let config_arg =
            format!("@{internal_socket_path}:/internal/get-config?token={internal_token}");
        let _ = xtls_api_socket_path;
        let (events, _) = watch::channel(ProcessEvent::Down);
        Self {
            core_link: core_link.into(),
            log_path: log_path.into(),
            log_limit,
            log_archives,
            config_arg,
            state: Arc::new(Mutex::new(State {
                child: None,
                log_tasks: Vec::new(),
                restart_count: 0,
                monitor_running: false,
                generation: 0,
            })),
            stopping: Arc::new(AtomicBool::new(false)),
            events,
        }
    }

    /// Subscribe to process lifecycle events. `Up` is emitted on every spawn,
    /// including restarts performed by the supervisor.
    pub fn subscribe(&self) -> watch::Receiver<ProcessEvent> {
        self.events.subscribe()
    }

    pub async fn current_generation(&self) -> u64 {
        self.state.lock().await.generation
    }

    pub fn core_link(&self) -> &str {
        &self.core_link
    }

    pub async fn start(&self) -> Result<u32, ProcessError> {
        self.stopping.store(false, Ordering::SeqCst);
        let mut state = self.state.lock().await;

        if let Some(child) = state.child.as_mut() {
            if child.try_wait()?.is_none() {
                return Ok(child.id().unwrap_or_default());
            }
            state.child = None;
        }

        let pid = self.spawn_child(&mut state).await?;
        state.restart_count = 0;

        if !state.monitor_running {
            state.monitor_running = true;
            let this = self.clone();
            tokio::spawn(async move { this.monitor().await });
        }

        Ok(pid)
    }

    async fn spawn_child(&self, state: &mut State) -> Result<u32, ProcessError> {
        let old_tasks = std::mem::take(&mut state.log_tasks);
        for task in old_tasks {
            let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
        }

        let log = Arc::new(Mutex::new(
            RotatingLog::open(&self.log_path, self.log_limit, self.log_archives).await?,
        ));

        let mut cmd = Command::new(&self.core_link);
        cmd.arg("-config")
            .arg(&self.config_arg)
            .arg("-format")
            .arg("json")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| ProcessError::Spawn(e.to_string()))?;
        let pid = child.id().unwrap_or_default();

        if let Some(stdout) = child.stdout.take() {
            let log = log.clone();
            state.log_tasks.push(tokio::spawn(async move { pump_log(stdout, log).await }));
        }
        if let Some(stderr) = child.stderr.take() {
            let log = log.clone();
            state.log_tasks.push(tokio::spawn(async move { pump_log(stderr, log).await }));
        }

        info!("Xray process started (pid {pid})");
        state.child = Some(child);
        state.generation = state.generation.saturating_add(1);
        self.events.send_replace(ProcessEvent::Up { pid, generation: state.generation });
        Ok(pid)
    }

    async fn monitor(&self) {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;

            let exited = {
                let mut state = self.state.lock().await;
                // Check `stopping` under the state lock so a concurrent
                // `start()` (which also takes the lock) cannot resurrect the
                // process between the check and `monitor_running = false`.
                if self.stopping.load(Ordering::SeqCst) {
                    state.monitor_running = false;
                    self.events.send_replace(ProcessEvent::Down);
                    return;
                }
                match state.child.as_mut() {
                    None => true,
                    Some(child) => match child.try_wait() {
                        Ok(Some(status)) => {
                            warn!("Xray process exited: {status}");
                            state.child = None;
                            self.events.send_replace(ProcessEvent::Down);
                            true
                        }
                        Ok(None) => false,
                        Err(e) => {
                            error!("Failed to poll Xray process: {e}");
                            state.child = None;
                            self.events.send_replace(ProcessEvent::Down);
                            true
                        }
                    },
                }
            };

            if !exited {
                continue;
            }

            let delay = {
                let mut state = self.state.lock().await;
                if self.stopping.load(Ordering::SeqCst) {
                    state.monitor_running = false;
                    self.events.send_replace(ProcessEvent::Down);
                    return;
                }
                let delay = backoff(state.restart_count);
                state.restart_count = state.restart_count.saturating_add(1);
                delay
            };
            warn!("Restarting Xray in {:?}", delay);
            tokio::time::sleep(delay).await;

            let mut state = self.state.lock().await;
            if self.stopping.load(Ordering::SeqCst) {
                state.monitor_running = false;
                self.events.send_replace(ProcessEvent::Down);
                return;
            }
            if state.child.is_none() {
                if let Err(e) = self.spawn_child(&mut state).await {
                    error!("Failed to restart Xray: {e}; will retry with backoff");
                }
            }
        }
    }

    pub async fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let mut state = self.state.lock().await;
        if let Some(mut child) = state.child.take() {
            if let Some(pid) = child.id() {
                info!("Sending SIGTERM to Xray process (pid {pid})");
                if unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } != 0 {
                    let e = std::io::Error::last_os_error();
                    warn!("Failed to send SIGTERM to Xray process (pid {pid}): {e}");
                }
            }

            let stopped_gracefully =
                match tokio::time::timeout(STOP_GRACE_PERIOD, child.wait()).await {
                    Ok(Ok(status)) => {
                        info!("Xray process stopped gracefully: {status}");
                        true
                    }
                    Ok(Err(e)) => {
                        warn!("Failed to wait for Xray process: {e}");
                        false
                    }
                    Err(_) => {
                        warn!(
                            "Xray process did not stop within {:?}; sending SIGKILL",
                            STOP_GRACE_PERIOD
                        );
                        false
                    }
                };

            if !stopped_gracefully {
                let _ = child.start_kill();
                let _ = child.wait().await;
                info!("Xray process killed");
            }
        }
        let log_tasks = std::mem::take(&mut state.log_tasks);
        for task in log_tasks {
            let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
        }
        state.restart_count = 0;
        self.events.send_replace(ProcessEvent::Down);
    }

    pub async fn status(&self) -> ProcessStatus {
        let mut state = self.state.lock().await;
        let (up, pid) = match state.child.as_mut() {
            Some(child) => match child.try_wait() {
                Ok(None) => (true, child.id()),
                Ok(Some(_)) | Err(_) => {
                    state.child = None;
                    (false, None)
                }
            },
            None => (false, None),
        };
        let raw = match pid {
            Some(pid) => format!("up {pid}"),
            None => "down".to_string(),
        };
        ProcessStatus { up, pid, raw }
    }

    pub async fn is_up(&self) -> bool {
        self.status().await.up
    }

    pub async fn get_core_version(&self) -> Option<CoreVersion> {
        match read_core_version(&self.core_link).await {
            Ok(v) => Some(v),
            Err(e) => {
                warn!("Failed to read xray core version: {e}");
                None
            }
        }
    }

    pub async fn tail_log_lines(&self, n: usize) -> Vec<String> {
        tail_lines(&self.log_path, n).await
    }

    pub async fn tail_status_line(&self) -> String {
        let status = self.status().await;
        match status.pid {
            Some(pid) => format!("up (pid {pid})"),
            None => "down".to_string(),
        }
    }
}

struct RotatingLog {
    path: PathBuf,
    file: tokio::fs::File,
    size: u64,
    limit: u64,
    archives: usize,
}

fn archive_path(path: &Path, index: usize) -> PathBuf {
    let mut path = path.as_os_str().to_os_string();
    path.push(format!(".{index}"));
    PathBuf::from(path)
}

impl RotatingLog {
    async fn open(path: impl AsRef<Path>, limit: u64, archives: usize) -> IoResult<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut file = tokio::fs::OpenOptions::new().create(true).write(true).open(&path).await?;
        let size = file.metadata().await?.len();
        file.seek(std::io::SeekFrom::End(0)).await?;

        let mut log = Self { path, file, size, limit, archives };
        if limit > 0 && size > limit {
            log.rotate().await?;
        }
        Ok(log)
    }

    async fn rotate(&mut self) -> IoResult<()> {
        if self.archives > 0 {
            if self.archives > 1 {
                let oldest = archive_path(&self.path, self.archives);
                match tokio::fs::remove_file(&oldest).await {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
                for index in (1..self.archives).rev() {
                    let from = archive_path(&self.path, index);
                    let to = archive_path(&self.path, index + 1);
                    match tokio::fs::rename(&from, &to).await {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e),
                    }
                }
            }
            let archive = archive_path(&self.path, 1);
            tokio::fs::copy(&self.path, &archive).await?;
        }

        self.file.set_len(0).await?;
        self.file.seek(std::io::SeekFrom::Start(0)).await?;
        self.size = 0;
        Ok(())
    }

    async fn write(&mut self, bytes: &[u8]) -> IoResult<()> {
        if bytes.is_empty() {
            return Ok(());
        }

        let mut data = bytes;
        if self.limit > 0 {
            let limit = usize::try_from(self.limit).unwrap_or(usize::MAX);
            if data.len() > limit {
                data = &data[data.len() - limit..];
            }
            if self.size.saturating_add(data.len() as u64) > self.limit {
                self.rotate().await?;
            }
        }

        self.file.write_all(data).await?;
        self.file.flush().await?;
        self.size = self.size.saturating_add(data.len() as u64);
        Ok(())
    }
}

async fn pump_log<R>(mut reader: R, log: Arc<Mutex<RotatingLog>>)
where
    R: AsyncRead + Unpin,
{
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let mut log = log.lock().await;
                if let Err(e) = log.write(&buf[..n]).await {
                    warn!("Failed to write Xray log: {e}");
                    break;
                }
            }
            Err(e) => {
                warn!("Failed to read Xray log: {e}");
                break;
            }
        }
    }
}

fn backoff(restart_count: u32) -> Duration {
    let secs = 1u64 << restart_count.min(5);
    Duration::from_secs(secs.min(30))
}

pub async fn tail_lines(path: impl AsRef<Path>, n: usize) -> Vec<String> {
    match tokio::fs::read_to_string(path).await {
        Ok(content) => {
            let lines: Vec<&str> = content.lines().filter(|l| !l.is_empty()).collect();
            let start = lines.len().saturating_sub(n);
            lines[start..].iter().map(|s| s.to_string()).collect()
        }
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{archive_path, RotatingLog};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_path(name: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("rw-node-log-{name}-{}-{id}", std::process::id()))
    }

    fn cleanup(path: &Path, archives: usize) {
        let _ = std::fs::remove_file(path);
        for index in 1..=archives {
            let _ = std::fs::remove_file(archive_path(path, index));
        }
    }

    #[tokio::test]
    async fn rotates_when_limit_is_reached() {
        let path = temp_path("rotate");
        let mut log = RotatingLog::open(&path, 6, 1).await.unwrap();
        log.write(b"abcd").await.unwrap();
        log.write(b"ef").await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"abcdef");

        log.write(b"ghij").await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"ghij");
        assert_eq!(std::fs::read(archive_path(&path, 1)).unwrap(), b"abcdef");

        log.write(b"klmnop").await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"klmnop");
        assert_eq!(std::fs::read(archive_path(&path, 1)).unwrap(), b"ghij");
        cleanup(&path, 1);
    }

    #[tokio::test]
    async fn shifts_older_archives() {
        let path = temp_path("archives");
        let mut log = RotatingLog::open(&path, 4, 3).await.unwrap();
        log.write(b"aa").await.unwrap();
        log.write(b"bb").await.unwrap();
        log.write(b"cc").await.unwrap();
        assert_eq!(std::fs::read(archive_path(&path, 1)).unwrap(), b"aabb");

        log.write(b"dd").await.unwrap();
        log.write(b"ee").await.unwrap();
        assert_eq!(std::fs::read(archive_path(&path, 1)).unwrap(), b"ccdd");
        assert_eq!(std::fs::read(archive_path(&path, 2)).unwrap(), b"aabb");

        log.write(b"ff").await.unwrap();
        log.write(b"gg").await.unwrap();
        assert_eq!(std::fs::read(archive_path(&path, 1)).unwrap(), b"eeff");
        assert_eq!(std::fs::read(archive_path(&path, 2)).unwrap(), b"ccdd");
        assert_eq!(std::fs::read(archive_path(&path, 3)).unwrap(), b"aabb");
        cleanup(&path, 3);
    }

    #[tokio::test]
    async fn zero_archives_only_truncates_current() {
        let path = temp_path("no-archives");
        let mut log = RotatingLog::open(&path, 4, 0).await.unwrap();
        log.write(b"abcd").await.unwrap();
        log.write(b"ef").await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"ef");
        assert!(!archive_path(&path, 1).exists());
        cleanup(&path, 0);
    }

    #[tokio::test]
    async fn zero_limit_disables_rotation() {
        let path = temp_path("unlimited");
        let mut log = RotatingLog::open(&path, 0, 1).await.unwrap();
        log.write(b"abcdef").await.unwrap();
        log.write(b"ghijkl").await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"abcdefghijkl");
        assert!(!archive_path(&path, 1).exists());
        cleanup(&path, 1);
    }
}
