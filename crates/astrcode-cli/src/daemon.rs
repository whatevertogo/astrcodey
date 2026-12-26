//! CLI subcommands for managing the shared AstrCode background daemon and OS user-level
//! background services (systemd --user on Linux, LaunchAgent on macOS, HKCU Run on Windows).

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    time::Duration,
};

use astrcode_infra::daemon::{
    DaemonEndpoint, DaemonPaths, LiveEndpointProbe, spawn_detached_command,
};
use astrcode_protocol::http::{DaemonClientKindDto, DaemonModeDto, DaemonStatusResponseDto};
use astrcode_server::http::DEFAULT_DAEMON_IDLE_GRACE;
use clap::Subcommand;

const BOOTSTRAP_LOCK_TIMEOUT: Duration = Duration::from_secs(15);
const START_READY_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const HTTP_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Subcommand)]
pub(crate) enum DaemonAction {
    /// 查看共享后台服务运行状态与已订阅客户端数
    Status {
        /// 显式指定 daemon 运行时目录（覆盖默认作用域）
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
    },
    /// 启动共享后台服务（若已有运行中实例则直接复用）
    Start {
        /// 监听地址
        #[arg(long, default_value = "127.0.0.1:3847")]
        addr: SocketAddr,
        /// 最后一个客户端断开且宽限期满后自动关闭后台服务
        #[arg(long)]
        auto_shutdown: bool,
        /// 末客户端断开后的空闲宽限期（毫秒）
        #[arg(long, default_value_t = DEFAULT_DAEMON_IDLE_GRACE.as_millis() as u64)]
        idle_grace_ms: u64,
        /// 显式指定 daemon 运行时目录
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
    },
    /// 优雅停止当前作用域的共享后台服务
    Stop {
        /// 显式指定 daemon 运行时目录
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
    },
    /// 注册为系统用户级后台服务（Linux systemd --user / macOS LaunchAgent / Windows 启动项）
    Install {
        /// 监听地址
        #[arg(long, default_value = "127.0.0.1:3847")]
        addr: SocketAddr,
    },
    /// 卸载系统用户级后台服务注册
    Uninstall,
}

pub(crate) async fn run(action: DaemonAction) -> ExitCode {
    let result = match action {
        DaemonAction::Status { runtime_dir } => return run_status(runtime_dir).await,
        DaemonAction::Start {
            addr,
            auto_shutdown,
            idle_grace_ms,
            runtime_dir,
        } => run_start(addr, auto_shutdown, idle_grace_ms, runtime_dir).await,
        DaemonAction::Stop { runtime_dir } => run_stop(runtime_dir).await,
        DaemonAction::Install { addr } => run_install(addr),
        DaemonAction::Uninstall => run_uninstall(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Daemon error: {error}");
            ExitCode::from(1)
        },
    }
}

fn build_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|error| format!("failed to build HTTP client: {error}"))
}

async fn fetch_status(
    client: &reqwest::Client,
    endpoint: &DaemonEndpoint,
) -> Option<DaemonStatusResponseDto> {
    let url = format!("{}/api/daemon/status", endpoint.http_base_url());
    let response = client.get(&url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json::<DaemonStatusResponseDto>().await.ok()
}

async fn probe_live_endpoint_async(paths: &DaemonPaths) -> Result<LiveEndpointProbe, String> {
    let paths = paths.clone();
    tokio::task::spawn_blocking(move || paths.probe_live_endpoint())
        .await
        .map_err(|error| format!("daemon probe task failed: {error}"))?
        .map_err(|error| format!("failed to probe daemon runtime directory: {error}"))
}

async fn is_daemon_lock_held_async(paths: &DaemonPaths) -> Result<bool, String> {
    let paths = paths.clone();
    tokio::task::spawn_blocking(move || paths.is_daemon_lock_held())
        .await
        .map_err(|error| format!("daemon lock check task failed: {error}"))?
        .map_err(|error| format!("failed to check daemon lock: {error}"))
}

async fn probe_healthy_status(
    paths: &DaemonPaths,
    client: &reqwest::Client,
) -> Option<DaemonStatusResponseDto> {
    let LiveEndpointProbe::Live(endpoint) = probe_live_endpoint_async(paths).await.ok()? else {
        return None;
    };
    fetch_status(client, &endpoint).await
}

fn print_daemon_ready(verb: &str, status: &DaemonStatusResponseDto) {
    println!(
        "AstrCode daemon {verb} at http://{} (pid {}, mode {})",
        status.addr,
        status.pid,
        format_mode(status.mode)
    );
}

async fn run_status(runtime_dir: Option<PathBuf>) -> ExitCode {
    let paths = DaemonPaths::resolve(runtime_dir);
    let probe = match probe_live_endpoint_async(&paths).await {
        Ok(probe) => probe,
        Err(error) => {
            eprintln!("Daemon error: {error}");
            return ExitCode::from(1);
        },
    };
    match probe {
        LiveEndpointProbe::Live(endpoint) => {
            let client = match build_http_client() {
                Ok(client) => client,
                Err(error) => {
                    eprintln!("Daemon error: {error}");
                    return ExitCode::from(1);
                },
            };
            if let Some(status) = fetch_status(&client, &endpoint).await {
                println!("AstrCode daemon is running");
                println!("  URL:        http://{}", status.addr);
                println!("  PID:        {}", status.pid);
                println!("  Instance:   {}", status.instance_id);
                println!("  Version:    {}", status.app_version);
                println!("  Mode:       {}", format_mode(status.mode));
                println!("  Clients:    {}", status.active_leases);
                if !status.client_counts.is_empty() {
                    let breakdown = status
                        .client_counts
                        .iter()
                        .map(|c| format!("{}={}", format_client_kind(c.kind), c.count))
                        .collect::<Vec<_>>()
                        .join(", ");
                    println!("  Breakdown:  {breakdown}");
                }
                println!("  Started:    {}", status.started_at);
                println!("  RuntimeDir: {}", paths.root().display());
                ExitCode::SUCCESS
            } else {
                println!(
                    "AstrCode daemon lock is held (pid {}), endpoint http://{} did not respond to \
                     status check",
                    endpoint.pid, endpoint.addr
                );
                ExitCode::from(3)
            }
        },
        LiveEndpointProbe::StartingOrStopping => {
            println!(
                "AstrCode daemon is starting or shutting down (runtime dir: {})",
                paths.root().display()
            );
            ExitCode::from(3)
        },
        LiveEndpointProbe::NotRunning | LiveEndpointProbe::StaleCleaned => {
            println!(
                "AstrCode daemon is not running (runtime dir: {})",
                paths.root().display()
            );
            ExitCode::from(3)
        },
        LiveEndpointProbe::InvalidEndpoint(reason) => {
            eprintln!("Daemon error: invalid daemon endpoint metadata: {reason}");
            ExitCode::from(1)
        },
    }
}

async fn run_start(
    addr: SocketAddr,
    auto_shutdown: bool,
    idle_grace_ms: u64,
    runtime_dir: Option<PathBuf>,
) -> Result<(), String> {
    let paths = DaemonPaths::resolve(runtime_dir.clone());
    let client = build_http_client()?;

    if let Some(status) = probe_healthy_status(&paths, &client).await {
        print_daemon_ready("is already running", &status);
        return Ok(());
    }

    let paths_for_lock = paths.clone();
    let _bootstrap_guard = tokio::task::spawn_blocking(move || {
        paths_for_lock.acquire_bootstrap_lock(BOOTSTRAP_LOCK_TIMEOUT)
    })
    .await
    .map_err(|error| format!("bootstrap lock task failed: {error}"))?
    .map_err(|error| format!("failed to acquire daemon bootstrap lock: {error}"))?;

    if let Some(status) = probe_healthy_status(&paths, &client).await {
        print_daemon_ready("is already running", &status);
        return Ok(());
    }

    let current_exe = std::env::current_exe()
        .map_err(|error| format!("failed to resolve current astrcode binary: {error}"))?;
    let mut command = build_detached_server_command(
        &current_exe,
        addr,
        auto_shutdown,
        idle_grace_ms,
        runtime_dir.as_deref(),
    );
    let spawned_pid = spawn_detached_command(&mut command)
        .map_err(|error| format!("failed to spawn detached AstrCode daemon: {error}"))?;

    let deadline = tokio::time::Instant::now() + START_READY_TIMEOUT;
    loop {
        if let Some(status) = probe_healthy_status(&paths, &client).await {
            print_daemon_ready("started", &status);
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "AstrCode daemon (pid {spawned_pid}) did not become ready within {}s",
                START_READY_TIMEOUT.as_secs()
            ));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn run_stop(runtime_dir: Option<PathBuf>) -> Result<(), String> {
    let paths = DaemonPaths::resolve(runtime_dir);
    let probe = probe_live_endpoint_async(&paths).await?;
    let endpoint = match probe {
        LiveEndpointProbe::Live(endpoint) => endpoint,
        LiveEndpointProbe::NotRunning | LiveEndpointProbe::StaleCleaned => {
            println!("AstrCode daemon is not running");
            return Ok(());
        },
        LiveEndpointProbe::StartingOrStopping => {
            return Err(
                "AstrCode daemon is currently starting or stopping; retry shortly".to_owned(),
            );
        },
        LiveEndpointProbe::InvalidEndpoint(reason) => {
            return Err(format!("invalid daemon endpoint metadata: {reason}"));
        },
    };

    let client = build_http_client()?;
    let url = format!("{}/api/shutdown", endpoint.http_base_url());
    let response = client
        .post(&url)
        .send()
        .await
        .map_err(|error| format!("failed to request daemon shutdown at {url}: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "daemon shutdown request at {url} failed with HTTP {}",
            response.status()
        ));
    }

    let deadline = tokio::time::Instant::now() + STOP_WAIT_TIMEOUT;
    loop {
        let lock_held = is_daemon_lock_held_async(&paths).await?;
        if !lock_held {
            println!(
                "AstrCode daemon stopped (was pid {} at http://{})",
                endpoint.pid, endpoint.addr
            );
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "AstrCode daemon (pid {}) did not exit within {}s after shutdown request",
                endpoint.pid,
                STOP_WAIT_TIMEOUT.as_secs()
            ));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn build_detached_server_command(
    current_exe: &Path,
    addr: SocketAddr,
    auto_shutdown: bool,
    idle_grace_ms: u64,
    runtime_dir: Option<&Path>,
) -> Command {
    let mut command = Command::new(current_exe);
    command.arg("server").arg("--addr").arg(addr.to_string());
    if auto_shutdown {
        command
            .arg("--auto-shutdown")
            .arg("--idle-grace-ms")
            .arg(idle_grace_ms.to_string());
    }
    if let Some(dir) = runtime_dir {
        command.arg("--runtime-dir").arg(dir);
    }
    command
}

fn format_mode(mode: DaemonModeDto) -> &'static str {
    match mode {
        DaemonModeDto::Pinned => "pinned (background resident)",
        DaemonModeDto::ManagedByLeases => "managed-by-leases (auto-shutdown)",
    }
}

fn format_client_kind(kind: DaemonClientKindDto) -> &'static str {
    match kind {
        DaemonClientKindDto::Desktop => "desktop",
        DaemonClientKindDto::Web => "web",
        DaemonClientKindDto::Cli => "cli",
        DaemonClientKindDto::Eval => "eval",
        DaemonClientKindDto::Acp => "acp",
        DaemonClientKindDto::Other => "other",
    }
}

// ── Cross-platform user-level OS background service registration ─────────

#[cfg(any(target_os = "linux", test))]
fn render_systemd_user_unit(exe: &Path, addr: SocketAddr) -> String {
    let quoted_exe = systemd_quote(exe);
    format!(
        "[Unit]\nDescription=AstrCode Shared Background \
         Daemon\nAfter=network.target\n\n[Service]\nType=simple\nExecStart={quoted_exe} server \
         --addr {addr}\nRestart=on-failure\nRestartSec=3\n\n[Install]\nWantedBy=default.target\n"
    )
}

#[cfg(any(target_os = "linux", test))]
fn systemd_quote(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let escaped = raw
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("\"{escaped}\"")
}

#[cfg(any(target_os = "macos", test))]
fn render_launchd_plist(exe: &Path, addr: SocketAddr) -> String {
    let exe_escaped = xml_escape(&exe.to_string_lossy());
    let addr_escaped = xml_escape(&addr.to_string());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
           <key>Label</key>\n\
           <string>com.astrcode.daemon</string>\n\
           <key>ProgramArguments</key>\n\
           <array>\n\
             <string>{exe_escaped}</string>\n\
             <string>server</string>\n\
             <string>--addr</string>\n\
             <string>{addr_escaped}</string>\n\
           </array>\n\
           <key>RunAtLoad</key>\n\
           <true/>\n\
           <key>KeepAlive</key>\n\
           <dict>\n\
             <key>SuccessfulExit</key>\n\
             <false/>\n\
           </dict>\n\
           <key>ProcessType</key>\n\
           <string>Background</string>\n\
         </dict>\n\
         </plist>\n"
    )
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(any(target_os = "windows", test))]
fn format_windows_run_command(exe: &Path, addr: SocketAddr) -> String {
    let sibling_gui_server = exe.with_file_name("astrcode-http-server.exe");
    if sibling_gui_server.is_file() {
        format!("\"{}\" --addr {addr}", sibling_gui_server.display())
    } else {
        format!("\"{}\" daemon start --addr {addr}", exe.display())
    }
}

fn run_install(addr: SocketAddr) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("failed to resolve current astrcode binary: {error}"))?;

    #[cfg(target_os = "linux")]
    {
        let unit_dir = astrcode_infra::user_home_dir()
            .join(".config")
            .join("systemd")
            .join("user");
        std::fs::create_dir_all(&unit_dir)
            .map_err(|error| format!("failed to create {}: {error}", unit_dir.display()))?;
        let unit_path = unit_dir.join("astrcode.service");
        std::fs::write(&unit_path, render_systemd_user_unit(&exe, addr))
            .map_err(|error| format!("failed to write {}: {error}", unit_path.display()))?;

        let reload = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status()
            .map_err(|error| format!("failed to run systemctl --user daemon-reload: {error}"))?;
        if !reload.success() {
            return Err("systemctl --user daemon-reload failed".to_owned());
        }
        let enable = Command::new("systemctl")
            .args(["--user", "enable", "--now", "astrcode.service"])
            .status()
            .map_err(|error| format!("failed to enable astrcode.service: {error}"))?;
        if !enable.success() {
            return Err("systemctl --user enable --now astrcode.service failed".to_owned());
        }
        println!(
            "Installed and started systemd user service: {}",
            unit_path.display()
        );
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        let agents_dir = astrcode_infra::user_home_dir()
            .join("Library")
            .join("LaunchAgents");
        std::fs::create_dir_all(&agents_dir)
            .map_err(|error| format!("failed to create {}: {error}", agents_dir.display()))?;
        let plist_path = agents_dir.join("com.astrcode.daemon.plist");
        std::fs::write(&plist_path, render_launchd_plist(&exe, addr))
            .map_err(|error| format!("failed to write {}: {error}", plist_path.display()))?;

        // SAFETY: `getuid` has no preconditions.
        let uid = unsafe { libc::getuid() };
        let domain = format!("gui/{uid}");
        let _ = Command::new("launchctl")
            .args(["bootout", &domain])
            .arg(&plist_path)
            .status();
        let status = Command::new("launchctl")
            .args(["bootstrap", &domain])
            .arg(&plist_path)
            .status()
            .map_err(|error| format!("failed to run launchctl bootstrap: {error}"))?;
        if !status.success() {
            return Err(format!(
                "launchctl bootstrap {domain} {} failed",
                plist_path.display()
            ));
        }
        println!(
            "Installed and loaded macOS LaunchAgent: {}",
            plist_path.display()
        );
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        let cmd_value = format_windows_run_command(&exe, addr);
        let status = Command::new("reg")
            .args([
                "add",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "AstrCodeDaemon",
                "/t",
                "REG_SZ",
                "/d",
                &cmd_value,
                "/f",
            ])
            .status()
            .map_err(|error| format!("failed to run reg add: {error}"))?;
        if !status.success() {
            return Err("failed to register Windows user startup entry AstrCodeDaemon".to_owned());
        }
        println!("Registered Windows user startup background entry (AstrCodeDaemon): {cmd_value}");
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (exe, addr);
        Err("OS background service installation is not supported on this platform".to_owned())
    }
}

fn run_uninstall() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let unit_path = astrcode_infra::user_home_dir()
            .join(".config")
            .join("systemd")
            .join("user")
            .join("astrcode.service");
        let disable = Command::new("systemctl")
            .args(["--user", "disable", "--now", "astrcode.service"])
            .output()
            .map_err(|error| format!("failed to run systemctl --user disable: {error}"))?;
        if !disable.status.success() {
            return Err(format!(
                "systemctl --user disable --now astrcode.service failed (exit {:?}): {}",
                disable.status.code(),
                String::from_utf8_lossy(&disable.stderr).trim()
            ));
        }
        if unit_path.exists() {
            std::fs::remove_file(&unit_path)
                .map_err(|error| format!("failed to remove {}: {error}", unit_path.display()))?;
        }
        let reload = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .output()
            .map_err(|error| format!("failed to run systemctl --user daemon-reload: {error}"))?;
        if !reload.status.success() {
            return Err(format!(
                "systemctl --user daemon-reload failed (exit {:?}): {}",
                reload.status.code(),
                String::from_utf8_lossy(&reload.stderr).trim()
            ));
        }
        println!("Uninstalled systemd user service: {}", unit_path.display());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        let plist_path = astrcode_infra::user_home_dir()
            .join("Library")
            .join("LaunchAgents")
            .join("com.astrcode.daemon.plist");
        // SAFETY: `getuid` has no preconditions.
        let uid = unsafe { libc::getuid() };
        let domain = format!("gui/{uid}");
        let bootout = Command::new("launchctl")
            .args(["bootout", &domain])
            .arg(&plist_path)
            .output()
            .map_err(|error| format!("failed to run launchctl bootout: {error}"))?;
        if !bootout.status.success() {
            return Err(format!(
                "launchctl bootout {domain} {} failed (exit {:?}): {}",
                plist_path.display(),
                bootout.status.code(),
                String::from_utf8_lossy(&bootout.stderr).trim()
            ));
        }
        if plist_path.exists() {
            std::fs::remove_file(&plist_path)
                .map_err(|error| format!("failed to remove {}: {error}", plist_path.display()))?;
        }
        println!("Uninstalled macOS LaunchAgent: {}", plist_path.display());
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        let delete = Command::new("reg")
            .args([
                "delete",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "AstrCodeDaemon",
                "/f",
            ])
            .output()
            .map_err(|error| format!("failed to run reg delete: {error}"))?;
        if !delete.status.success() {
            return Err(format!(
                "failed to remove Windows startup entry AstrCodeDaemon (exit {:?}): {}",
                delete.status.code(),
                String::from_utf8_lossy(&delete.stderr).trim()
            ));
        }
        println!("Removed Windows user startup background entry (AstrCodeDaemon)");
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Err("OS background service uninstallation is not supported on this platform".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_os_service_definitions() {
        let addr: SocketAddr = "127.0.0.1:3847".parse().unwrap();

        let unit = render_systemd_user_unit(Path::new("/usr/local/bin/astrcode"), addr);
        assert!(
            unit.contains("ExecStart=\"/usr/local/bin/astrcode\" server --addr 127.0.0.1:3847")
        );
        assert!(unit.contains("WantedBy=default.target"));
        assert_eq!(
            systemd_quote(Path::new("/opt/100%local/astrcode")),
            "\"/opt/100%%local/astrcode\""
        );

        let plist = render_launchd_plist(Path::new("/Applications/AstrCode & Co/astrcode"), addr);
        assert!(plist.contains("<string>com.astrcode.daemon</string>"));
        assert!(plist.contains("/Applications/AstrCode &amp; Co/astrcode"));
        assert!(plist.contains("<key>ProcessType</key>"));
        assert!(plist.contains("<string>Background</string>"));

        let win_cmd =
            format_windows_run_command(Path::new(r"C:\Program Files\AstrCode\astrcode.exe"), addr);
        assert_eq!(
            win_cmd,
            r#""C:\Program Files\AstrCode\astrcode.exe" daemon start --addr 127.0.0.1:3847"#
        );
    }
}
