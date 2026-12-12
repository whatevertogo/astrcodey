//! astrcode CLI —— multitool 入口点。
//!
//! 单个 `astrcode` 二进制包含所有运行模式：
//! - `tui`：交互式终端（默认行为）
//! - `exec`：无头单次执行
//! - `server`：HTTP/SSE 后端服务器
//! - `acp`：ACP stdio 服务器
//! - `version`：版本信息

mod daemon;
mod exec;
mod transport;
mod tui;

use std::{net::SocketAddr, path::PathBuf, process::ExitCode, sync::Arc, time::Duration};

use astrcode_core::{
    permission::ApprovalMode,
    transport::{TransportFeature, TransportProfile},
};
use astrcode_runtime::{BootstrapOptions, bootstrap_with};
use astrcode_server::{
    bootstrap::RuntimeApp,
    http::{
        DEFAULT_DAEMON_IDLE_GRACE, DEFAULT_DAEMON_STARTUP_GRACE, DaemonLifecycleMode,
        DaemonServerOptions, run_http_server, spawn_shutdown_signal_listener,
    },
};
use clap::{Parser, Subcommand};

fn cli_approval_bootstrap_opts(yolo: bool, manual: bool) -> BootstrapOptions {
    let approval_mode_override = if yolo {
        Some(ApprovalMode::Yolo)
    } else if manual {
        Some(ApprovalMode::Manual)
    } else {
        None
    };
    BootstrapOptions {
        default_approval_mode_if_unset: Some(ApprovalMode::Yolo),
        approval_mode_override,
        transport_profile: TransportProfile::default(),
        ..Default::default()
    }
}

const CLI_VERSION: &str = env!("ASTRCODE_VERSION_DISPLAY");

/// CLI 顶层参数结构。
#[derive(Parser)]
#[command(
    name = "astrcode",
    version = CLI_VERSION,
    about = "AI coding agent platform"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

/// 支持的子命令枚举。
#[derive(Subcommand)]
enum Commands {
    /// 启动交互式终端 UI（默认）
    Tui {
        /// 工具审批：跳过 Ask，自动放行（覆盖 config 中的 approvalMode）
        #[arg(long)]
        yolo: bool,
        /// 工具审批：敏感操作需确认（覆盖 config）
        #[arg(long)]
        manual: bool,
    },
    /// 执行单次提示（无头模式）
    Exec {
        /// 提示文本
        prompt: String,
        /// 输出模式：jsonl
        #[arg(long)]
        jsonl: bool,
        /// 超时时间（秒）
        #[arg(long, default_value = "600")]
        timeout: u64,
        #[arg(long)]
        yolo: bool,
        #[arg(long)]
        manual: bool,
    },
    /// 启动 HTTP/SSE 后端服务器
    Server {
        /// 监听地址
        #[arg(long, default_value = "127.0.0.1:3847")]
        addr: SocketAddr,
        /// 最后一个客户端断开且空闲宽限期满后自动关闭
        #[arg(long)]
        auto_shutdown: bool,
        /// 末客户端断开后的空闲宽限期（毫秒）
        #[arg(long, default_value_t = DEFAULT_DAEMON_IDLE_GRACE.as_millis() as u64)]
        idle_grace_ms: u64,
        /// 启动后无任何客户端附着时的宽限期（毫秒）
        #[arg(long, default_value_t = DEFAULT_DAEMON_STARTUP_GRACE.as_millis() as u64)]
        startup_grace_ms: u64,
        /// 显式指定 daemon 运行时目录
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
    },
    /// 管理共享后台常驻服务（status / start / stop / install / uninstall）
    Daemon {
        #[command(subcommand)]
        action: daemon::DaemonAction,
    },
    /// 启动 ACP (Agent Client Protocol) stdio 服务器
    Acp,
    /// 显示版本信息
    Version,
}

async fn bootstrap_server_app(
    transport_profile: TransportProfile,
) -> Result<Arc<RuntimeApp>, astrcode_runtime::BootstrapError> {
    bootstrap_with(BootstrapOptions {
        transport_profile,
        ..BootstrapOptions::default()
    })
    .await
    .map(|runtime| RuntimeApp::new(Arc::new(runtime)))
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    // TUI 模式禁用 stderr 日志，避免破坏终端 UI
    let _guard = match &cli.command {
        None | Some(Commands::Tui { .. }) => {
            astrcode_infra::log::init_with(astrcode_infra::log::LogOptions {
                stderr_enabled: false,
                ..astrcode_infra::log::LogOptions::default()
            })
        },
        _ => astrcode_infra::log::init(),
    };

    let command = cli.command.unwrap_or(Commands::Tui {
        yolo: false,
        manual: false,
    });

    match command {
        Commands::Tui { yolo, manual } => {
            if yolo && manual {
                eprintln!("error: --yolo and --manual are mutually exclusive");
                return ExitCode::from(2);
            }
            if let Err(e) = tui::run(cli_approval_bootstrap_opts(yolo, manual)).await {
                eprintln!("TUI error: {e}");
                return ExitCode::from(1);
            }
        },
        Commands::Exec {
            prompt,
            jsonl,
            timeout,
            yolo,
            manual,
        } => {
            if yolo && manual {
                eprintln!("error: --yolo and --manual are mutually exclusive");
                return ExitCode::from(2);
            }
            if let Err(e) = exec::run(
                &prompt,
                jsonl,
                timeout,
                cli_approval_bootstrap_opts(yolo, manual),
            )
            .await
            {
                eprintln!("Exec error: {e}");
                return ExitCode::from(1);
            }
        },
        Commands::Server {
            addr,
            auto_shutdown,
            idle_grace_ms,
            startup_grace_ms,
            runtime_dir,
        } => {
            let server_app = match bootstrap_server_app(TransportProfile::new([
                TransportFeature::AuthenticatedHttp,
            ]))
            .await
            {
                Ok(app) => app,
                Err(e) => {
                    tracing::error!("Bootstrap failed: {e}");
                    return ExitCode::from(1);
                },
            };
            spawn_shutdown_signal_listener(Arc::clone(&server_app));
            let options = DaemonServerOptions {
                addr,
                runtime_dir,
                lifecycle: DaemonLifecycleMode::from_flags(
                    auto_shutdown,
                    Duration::from_millis(startup_grace_ms),
                    Duration::from_millis(idle_grace_ms),
                ),
                advertise_endpoint: true,
            };
            if let Err(e) = run_http_server(server_app, options).await {
                tracing::error!("Server failed: {e}");
                return ExitCode::from(1);
            }
        },
        Commands::Daemon { action } => return daemon::run(action).await,
        Commands::Acp => {
            let server_app = match bootstrap_server_app(TransportProfile::default()).await {
                Ok(app) => app,
                Err(e) => {
                    tracing::error!("Bootstrap failed: {e}");
                    return ExitCode::from(1);
                },
            };
            if let Err(e) = astrcode_server::acp::run_acp_server(server_app).await {
                tracing::error!("ACP server failed: {e}");
                return ExitCode::from(1);
            }
        },
        Commands::Version => {
            println!("astrcode {CLI_VERSION}");
        },
    }

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn cli_version_flag_and_subcommand_share_format() {
        let rendered = Cli::command().render_version();
        assert_eq!(rendered.trim_end(), format!("astrcode {CLI_VERSION}"));
        assert!(CLI_VERSION.starts_with(env!("CARGO_PKG_VERSION")));
    }
}
