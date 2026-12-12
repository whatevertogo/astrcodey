#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{ErrorKind, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

fn instance_lock_path() -> PathBuf {
    astrcode_infra::daemon::DaemonPaths::for_current_process().desktop_lock_path()
}

fn instance_info_path() -> PathBuf {
    astrcode_infra::daemon::DaemonPaths::for_current_process().desktop_instance_path()
}

const RETRY_INTERVAL: Duration = Duration::from_millis(100);
const LISTENER_POLL_INTERVAL: Duration = Duration::from_millis(25);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_millis(500);
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ACTIVATION_PAYLOAD_BYTES: usize = 4096;
const MAX_ACTIVATION_RESPONSE_BYTES: usize = 512;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstanceInfo {
    port: u16,
    token: String,
    pid: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivationRequest {
    token: String,
    action: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivationResponse {
    ok: bool,
}

/// Single mutex-guarded state machine for deferred window activation.
///
/// Holding `app_handle`, `main_window_ready`, and `pending_focus` under one lock
/// eliminates the lost-wakeup race between activation requests and startup readiness.
struct FocusState<H> {
    app_handle: Option<H>,
    main_window_ready: bool,
    pending_focus: bool,
}

impl<H: Clone> FocusState<H> {
    fn new() -> Self {
        Self {
            app_handle: None,
            main_window_ready: false,
            pending_focus: false,
        }
    }

    fn attach_handle(&mut self, handle: H) -> Option<H> {
        self.app_handle = Some(handle);
        self.take_ready_target()
    }

    fn mark_ready(&mut self) -> Option<H> {
        self.main_window_ready = true;
        self.take_ready_target()
    }

    fn request_focus(&mut self) -> Option<H> {
        self.pending_focus = true;
        self.take_ready_target()
    }

    fn requeue_focus(&mut self) {
        self.pending_focus = true;
    }

    fn take_ready_target(&mut self) -> Option<H> {
        if !self.pending_focus || !self.main_window_ready {
            return None;
        }
        let handle = self.app_handle.clone()?;
        self.pending_focus = false;
        Some(handle)
    }
}

pub enum InstanceBootstrap {
    Primary(Arc<InstanceCoordinator>),
    ActivatedExisting,
}

pub struct InstanceCoordinator {
    _lock_file: File,
    info_path: PathBuf,
    focus_state: Arc<Mutex<FocusState<AppHandle>>>,
    listener_shutdown: Arc<AtomicBool>,
    listener_handle: Mutex<Option<JoinHandle<()>>>,
}

impl InstanceCoordinator {
    pub fn bootstrap() -> Result<InstanceBootstrap> {
        let lock_path = instance_lock_path();
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建实例目录失败: {}", parent.display()))?;
        }

        let lock_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("打开实例锁失败: {}", lock_path.display()))?;

        match lock_file.try_lock() {
            Ok(()) => Self::start_primary_at(lock_file, instance_info_path())
                .map(InstanceBootstrap::Primary),
            Err(TryLockError::Error(e))
                if !matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::PermissionDenied
                ) =>
            {
                Err(e).with_context(|| format!("获取实例锁失败: {}", lock_path.display()))
            },
            Err(_) => {
                Self::notify_existing()?;
                Ok(InstanceBootstrap::ActivatedExisting)
            },
        }
    }

    fn start_primary_at(lock_file: File, info_path: PathBuf) -> Result<Arc<Self>> {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .context("绑定实例监听端口失败")?;
        listener.set_nonblocking(true)?;

        let info = InstanceInfo {
            port: listener.local_addr()?.port(),
            token: random_hex_token()?,
            pid: std::process::id(),
        };

        let payload = serde_json::to_string_pretty(&info)?;
        write_instance_info_atomic(&info_path, payload.as_bytes())?;

        let listener_shutdown = Arc::new(AtomicBool::new(false));
        let focus_state = Arc::new(Mutex::new(FocusState::new()));

        let listener_handle = {
            let listener_shutdown = Arc::clone(&listener_shutdown);
            let focus_state = Arc::clone(&focus_state);
            let token = info.token.clone();
            std::thread::Builder::new()
                .name("astrcode-instance-listener".to_owned())
                .spawn(move || {
                    run_listener(
                        listener,
                        &listener_shutdown,
                        &token,
                        CLIENT_IO_TIMEOUT,
                        move || dispatch_focus(&focus_state),
                    );
                })
                .inspect_err(|_| {
                    let _ = fs::remove_file(&info_path);
                })
                .context("启动单实例监听线程失败")?
        };

        Ok(Arc::new(Self {
            _lock_file: lock_file,
            info_path,
            focus_state,
            listener_shutdown,
            listener_handle: Mutex::new(Some(listener_handle)),
        }))
    }

    fn notify_existing() -> Result<()> {
        let info_path = instance_info_path();
        let deadline = std::time::Instant::now() + ACTIVATION_TIMEOUT;

        loop {
            if let Ok(raw) = fs::read_to_string(&info_path)
                && let Ok(info) = serde_json::from_str::<InstanceInfo>(&raw)
                && send_focus_request(&info).is_ok()
            {
                return Ok(());
            }

            if std::time::Instant::now() >= deadline {
                return Err(anyhow!(
                    "已有实例在运行，但未在 {:?} 内响应",
                    ACTIVATION_TIMEOUT
                ));
            }
            std::thread::sleep(RETRY_INTERVAL);
        }
    }

    pub fn attach_app_handle(&self, handle: AppHandle) {
        let target = {
            let mut state = self.focus_state.lock().unwrap_or_else(|e| e.into_inner());
            state.attach_handle(handle)
        };
        if let Some(target) = target {
            try_show_main_window(&self.focus_state, &target);
        }
    }

    pub fn mark_main_window_ready(&self) {
        let target = {
            let mut state = self.focus_state.lock().unwrap_or_else(|e| e.into_inner());
            state.mark_ready()
        };
        if let Some(target) = target {
            try_show_main_window(&self.focus_state, &target);
        }
    }

    pub fn shutdown(&self) {
        self.listener_shutdown.store(true, Ordering::SeqCst);

        let handle = self
            .listener_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = handle
            && handle.thread().id() != std::thread::current().id()
            && handle.join().is_err()
        {
            tracing::warn!("single-instance listener thread panicked during shutdown");
        }

        if let Ok(raw) = fs::read_to_string(&self.info_path)
            && let Ok(info) = serde_json::from_str::<InstanceInfo>(&raw)
            && info.pid == std::process::id()
        {
            let _ = fs::remove_file(&self.info_path);
        }
    }
}

impl Drop for InstanceCoordinator {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn write_instance_info_atomic(info_path: &Path, payload: &[u8]) -> Result<()> {
    let parent = info_path
        .parent()
        .ok_or_else(|| anyhow!("实例信息路径缺少父目录: {}", info_path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("创建实例目录失败: {}", parent.display()))?;

    let suffix = random_hex_bytes::<8>()?;
    let file_name = info_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("instance.json");
    let tmp_path = parent.join(format!(".{file_name}.{}.{suffix}.tmp", std::process::id()));

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);

    let mut tmp_file = options
        .open(&tmp_path)
        .with_context(|| format!("创建实例临时文件失败: {}", tmp_path.display()))?;

    if let Err(err) = tmp_file
        .write_all(payload)
        .and_then(|()| tmp_file.sync_all())
    {
        drop(tmp_file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("写入实例临时文件失败: {}", tmp_path.display()));
    }
    drop(tmp_file);

    if let Err(err) = fs::rename(&tmp_path, info_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "原子替换实例文件失败: {} -> {}",
                tmp_path.display(),
                info_path.display()
            )
        });
    }
    Ok(())
}

fn read_bounded_utf8(stream: &mut TcpStream, max_bytes: usize) -> Option<String> {
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    std::io::Read::by_ref(stream)
        .take(limit)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&lhs, &rhs) in a.iter().zip(b.iter()) {
        diff |= lhs ^ rhs;
    }
    diff == 0
}

fn send_focus_request(info: &InstanceInfo) -> Result<()> {
    let mut stream = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], info.port)),
        CONNECT_TIMEOUT,
    )?;
    stream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    stream.set_read_timeout(Some(CONNECT_TIMEOUT))?;

    let payload = serde_json::to_vec(&ActivationRequest {
        token: info.token.clone(),
        action: "focus".to_string(),
    })?;
    stream.write_all(&payload)?;
    stream.shutdown(Shutdown::Write)?;

    let response = read_bounded_utf8(&mut stream, MAX_ACTIVATION_RESPONSE_BYTES)
        .ok_or_else(|| anyhow!("读取激活响应失败或响应超限"))?;
    let resp: ActivationResponse = serde_json::from_str(response.trim())?;
    if !resp.ok {
        return Err(anyhow!("激活请求被拒绝"));
    }
    Ok(())
}

fn handle_activation_stream(
    mut stream: TcpStream,
    expected_token: &str,
    io_timeout: Duration,
) -> bool {
    // Accepted sockets can inherit non-blocking mode from the listener on BSD/macOS;
    // reset to blocking so read/write timeouts apply predictably.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(io_timeout));
    let _ = stream.set_write_timeout(Some(io_timeout));

    let accepted = read_bounded_utf8(&mut stream, MAX_ACTIVATION_PAYLOAD_BYTES)
        .and_then(|payload| serde_json::from_str::<ActivationRequest>(payload.trim()).ok())
        .is_some_and(|req| {
            constant_time_eq(req.token.as_bytes(), expected_token.as_bytes())
                && req.action == "focus"
        });

    let resp = ActivationResponse { ok: accepted };
    if let Ok(data) = serde_json::to_vec(&resp) {
        let _ = stream.write_all(&data);
    }
    accepted
}

fn run_listener<F>(
    listener: TcpListener,
    shutdown: &AtomicBool,
    expected_token: &str,
    io_timeout: Duration,
    on_activate: F,
) where
    F: Fn(),
{
    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                if handle_activation_stream(stream, expected_token, io_timeout) {
                    on_activate();
                }
            },
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                std::thread::sleep(LISTENER_POLL_INTERVAL);
            },
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset | ErrorKind::TimedOut
                ) =>
            {
                tracing::debug!(error = %err, "transient single-instance listener accept error");
            },
            Err(err) => {
                tracing::error!(
                    error = %err,
                    "fatal single-instance listener accept error; stopping listener"
                );
                break;
            },
        }
    }
}

fn dispatch_focus(focus_state: &Arc<Mutex<FocusState<AppHandle>>>) {
    let target = {
        let mut state = focus_state.lock().unwrap_or_else(|e| e.into_inner());
        state.request_focus()
    };
    if let Some(handle) = target {
        try_show_main_window(focus_state, &handle);
    }
}

fn try_show_main_window(focus_state: &Arc<Mutex<FocusState<AppHandle>>>, handle: &AppHandle) {
    if handle.get_webview_window("main").is_none() || crate::tray::show_main_window(handle).is_err()
    {
        let mut state = focus_state.lock().unwrap_or_else(|e| e.into_inner());
        state.requeue_focus();
    }
}

fn random_hex_bytes<const N: usize>() -> Result<String> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("生成实例随机令牌失败: {e}"))?;
    Ok(astrcode_infra::encode_lower_hex(&bytes))
}

fn random_hex_token() -> Result<String> {
    random_hex_bytes::<32>()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[test]
    fn focus_state_handles_all_readiness_orderings_without_lost_wakeup() {
        // Focus requested before handle attach and window readiness.
        let mut state = FocusState::new();
        assert_eq!(state.request_focus(), None);
        assert_eq!(state.attach_handle("app"), None);
        assert_eq!(state.mark_ready(), Some("app"));
        assert_eq!(state.mark_ready(), None);

        // Window ready before handle attach, then focus requested before attach.
        let mut state = FocusState::new();
        assert_eq!(state.mark_ready(), None);
        assert_eq!(state.request_focus(), None);
        assert_eq!(state.attach_handle("app"), Some("app"));

        // Ready and attached before focus arrives.
        let mut state = FocusState::new();
        assert_eq!(state.attach_handle("app"), None);
        assert_eq!(state.mark_ready(), None);
        assert_eq!(state.request_focus(), Some("app"));
        assert_eq!(state.request_focus(), Some("app"));

        // Requeue after failed show_main_window retries cleanly on next readiness transition.
        state.requeue_focus();
        assert_eq!(state.mark_ready(), Some("app"));
    }

    #[test]
    fn write_instance_info_atomic_replaces_file_without_leaving_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let info_path = dir.path().join("desktop-instance.json");

        write_instance_info_atomic(&info_path, br#"{"port":1,"token":"a","pid":1}"#).unwrap();
        write_instance_info_atomic(&info_path, br#"{"port":2,"token":"b","pid":2}"#).unwrap();

        let content = fs::read_to_string(&info_path).unwrap();
        assert_eq!(content, r#"{"port":2,"token":"b","pid":2}"#);

        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["desktop-instance.json".to_owned()]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&info_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn listener_validates_token_enforces_size_cap_and_timeout_and_joins_on_shutdown() {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = random_hex_token().unwrap();

        let shutdown = Arc::new(AtomicBool::new(false));
        let activations = Arc::new(AtomicUsize::new(0));
        let (activated_tx, activated_rx) = std::sync::mpsc::channel();
        let handle = {
            let shutdown = Arc::clone(&shutdown);
            let activations = Arc::clone(&activations);
            let token = token.clone();
            std::thread::spawn(move || {
                run_listener(
                    listener,
                    &shutdown,
                    &token,
                    Duration::from_millis(80),
                    move || {
                        activations.fetch_add(1, Ordering::SeqCst);
                        let _ = activated_tx.send(());
                    },
                );
            })
        };

        // 1. Valid activation succeeds.
        let valid_info = InstanceInfo {
            port,
            token: token.clone(),
            pid: std::process::id(),
        };
        send_focus_request(&valid_info).unwrap();
        activated_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(activations.load(Ordering::SeqCst), 1);

        // 2. Wrong token is rejected.
        let wrong_token = InstanceInfo {
            port,
            token: "00".repeat(32),
            pid: std::process::id(),
        };
        assert!(send_focus_request(&wrong_token).is_err());
        assert_eq!(activations.load(Ordering::SeqCst), 1);

        // 3. Oversized payload exceeding MAX_ACTIVATION_PAYLOAD_BYTES is rejected immediately.
        {
            let mut stream = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port))).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            let oversized = vec![b'x'; MAX_ACTIVATION_PAYLOAD_BYTES + 256];
            let _ = stream.write_all(&oversized);
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            let resp: ActivationResponse = serde_json::from_str(response.trim()).unwrap();
            assert!(!resp.ok);
        }
        assert_eq!(activations.load(Ordering::SeqCst), 1);

        // 4. Stalled client times out instead of blocking subsequent activations.
        let _stalled = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port))).unwrap();
        std::thread::sleep(Duration::from_millis(120));
        send_focus_request(&valid_info).unwrap();
        activated_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(activations.load(Ordering::SeqCst), 2);
        drop(_stalled);

        // 5. Shutdown stops the listener thread so join completes cleanly.
        shutdown.store(true, Ordering::SeqCst);
        handle.join().unwrap();
    }
}
