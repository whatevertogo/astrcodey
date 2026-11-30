//! 进程内传输层 —— 服务器在 tokio 任务中运行，无需子进程。
//!
//! 通过 mpsc 通道发送命令，通过 broadcast 通道接收事件，
//! 实现客户端与服务器的进程内通信。

use std::sync::Arc;

use astrcode_client::transport::{ClientTransport, TransportError};
use astrcode_protocol::{commands::ClientCommand, events::ClientNotification};
use astrcode_server::bootstrap;
use tokio::sync::{broadcast, mpsc, watch};

const CLIENT_COMMAND_CAPACITY: usize = 128;
const EVENT_CHANNEL_CAPACITY: usize = 1024;

#[derive(Debug, Clone)]
enum BootstrapState {
    Starting,
    Ready,
    Failed(String),
}

/// 进程内传输实现，在后台 tokio 任务中运行服务器。
///
/// 命令通过 `cmd_tx`（mpsc 通道）发送到服务器任务，
/// 事件通过 `event_tx` 广播给所有订阅者。
pub struct InProcessTransport {
    /// 命令发送端，将 ClientCommand 发送到服务器处理循环；shutdown 时 take 以关闭通道
    cmd_tx: parking_lot::Mutex<Option<mpsc::Sender<ClientCommand>>>,
    /// 事件广播发送端，服务器处理完命令后通过此通道广播通知
    event_tx: broadcast::Sender<ClientNotification>,
    ready_rx: watch::Receiver<BootstrapState>,
    server_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl InProcessTransport {
    /// 可覆盖审批模式等启动选项的进程内传输。
    pub fn start_with(bootstrap_opts: bootstrap::BootstrapOptions) -> Self {
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<ClientCommand>(CLIENT_COMMAND_CAPACITY);
        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let (ready_tx, ready_rx) = watch::channel(BootstrapState::Starting);
        let tx = event_tx.clone();

        // 在后台 tokio 任务中运行服务器
        let server_task = tokio::spawn(async move {
            // 引导服务器运行时（加载配置、初始化组件等）
            let runtime = match bootstrap::bootstrap_with(bootstrap_opts).await {
                Ok(rt) => Arc::new(rt),
                Err(e) => {
                    let message = e.to_string();
                    let _ = ready_tx.send(BootstrapState::Failed(message.clone()));
                    // 引导失败时通过事件通道通知客户端
                    let _ = tx.send(ClientNotification::Error {
                        code: -32603,
                        message,
                    });
                    return;
                },
            };

            let server_app = bootstrap::ServerApp::new(runtime);
            server_app.initialize().await;
            let handler = server_app.command_handle().clone();
            let mut notifications = server_app.event_bus().subscribe_all_notifications();
            let event_tx = tx.clone();
            let event_forwarder = tokio::spawn(async move {
                loop {
                    match notifications.recv().await {
                        Ok(notification) => {
                            let _ = event_tx.send(notification);
                        },
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(
                                skipped,
                                "in-process event forwarder lagged; resuming with latest events"
                            );
                        },
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            let _ = ready_tx.send(BootstrapState::Ready);
            while let Some(cmd) = cmd_rx.recv().await {
                if let Err(e) = handler.handle(cmd).await {
                    // handler 内部已将错误事件广播给客户端，此处只做日志记录
                    tracing::error!("Command handler error: {e}");
                }
            }
            server_app.shutdown().await;
            event_forwarder.abort();
            let _ = event_forwarder.await;
        });

        Self {
            cmd_tx: parking_lot::Mutex::new(Some(cmd_tx)),
            event_tx,
            ready_rx,
            server_task: tokio::sync::Mutex::new(Some(server_task)),
        }
    }

    /// 关闭命令通道并等待后台服务器完成优雅停机（含扩展关闭与事件刷盘）。
    pub async fn shutdown(&self) {
        let _ = self.cmd_tx.lock().take();
        let server_task = self.server_task.lock().await.take();
        if let Some(server_task) = server_task
            && let Err(error) = server_task.await
        {
            tracing::warn!(%error, "in-process server task panicked during shutdown");
        }
    }

    async fn wait_until_ready(&self) -> Result<(), TransportError> {
        wait_for_bootstrap_ready(self.ready_rx.clone()).await
    }
}

async fn wait_for_bootstrap_ready(
    mut ready_rx: watch::Receiver<BootstrapState>,
) -> Result<(), TransportError> {
    loop {
        match &*ready_rx.borrow() {
            BootstrapState::Ready => return Ok(()),
            BootstrapState::Failed(message) => {
                return Err(TransportError::Connection(format!(
                    "server bootstrap failed: {message}"
                )));
            },
            BootstrapState::Starting => {},
        }

        if ready_rx.changed().await.is_err() {
            return Err(TransportError::Connection(
                "server task ended before bootstrap completed".into(),
            ));
        }
    }
}

#[async_trait::async_trait]
impl ClientTransport for InProcessTransport {
    /// 通过 mpsc 通道发送命令到服务器任务。
    async fn send(&self, command: &ClientCommand) -> Result<(), TransportError> {
        self.wait_until_ready().await?;
        let cmd_tx = self
            .cmd_tx
            .lock()
            .clone()
            .ok_or_else(|| TransportError::Connection("server task closed".into()))?;
        cmd_tx
            .send(command.clone())
            .await
            .map_err(|_| TransportError::Connection("server task ended".into()))
    }

    /// 订阅事件通道，返回一个新的接收端。
    async fn subscribe(&self) -> Result<broadcast::Receiver<ClientNotification>, TransportError> {
        Ok(self.event_tx.subscribe())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn wait_for_bootstrap_ready_returns_bootstrap_failure() {
        let (ready_tx, ready_rx) = watch::channel(BootstrapState::Starting);
        ready_tx
            .send(BootstrapState::Failed("bad config".into()))
            .unwrap();

        let error = wait_for_bootstrap_ready(ready_rx).await.unwrap_err();

        assert!(error.to_string().contains("server bootstrap failed"));
        assert!(error.to_string().contains("bad config"));
    }

    #[tokio::test]
    async fn wait_for_bootstrap_ready_accepts_ready_state() {
        let (_ready_tx, ready_rx) = watch::channel(BootstrapState::Ready);

        wait_for_bootstrap_ready(ready_rx).await.unwrap();
    }
}
