//! 进程内客户端与通知流 —— 服务器在同一进程内运行，无需子进程或跨进程序列化。
//!
//! 引导阶段在后台任务中异步执行，使 TUI 能在引导完成前立即进入原始终端模式并绘制首帧；
//! 引导就绪后直接调用 `ServerApp::command_handle()` 分发命令，并通过广播通道订阅通知流。

use std::sync::Arc;

use astrcode_core::event::{DurableEventPayload, EventPayload};
use astrcode_protocol::{
    commands::ClientCommand, events::ClientNotification, transport::TransportError,
};
use astrcode_server::{HandlerError, bootstrap};
use tokio::sync::{broadcast, watch};

const EVENT_CHANNEL_CAPACITY: usize = 1024;

/// 进程内客户端操作可能产生的错误。
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("Transport error: {0}")]
    Transport(#[from] TransportError),
    #[error("Server error: {0}")]
    Server(String),
    #[error("Stream disconnected")]
    StreamDisconnected,
    #[error("Stream lagged and skipped {skipped} notifications")]
    StreamLagged { skipped: u64 },
}

/// 事件流错误类型。
#[derive(Debug, thiserror::Error)]
pub enum StreamError {
    #[error("Stream disconnected")]
    Disconnected,
    #[error("Stream lagged and skipped {skipped} notifications")]
    Lagged { skipped: u64 },
}

/// 服务端通知流的订阅接收器。
pub struct NotificationStream {
    rx: broadcast::Receiver<ClientNotification>,
    disconnected: bool,
    lagged: Option<u64>,
}

impl NotificationStream {
    fn new(rx: broadcast::Receiver<ClientNotification>) -> Self {
        Self {
            rx,
            disconnected: false,
            lagged: None,
        }
    }

    /// 异步接收下一条通知。
    pub async fn recv(&mut self) -> Result<ClientNotification, StreamError> {
        if let Some(skipped) = self.lagged.take() {
            return Err(StreamError::Lagged { skipped });
        }
        if self.disconnected {
            return Err(StreamError::Disconnected);
        }
        match self.rx.recv().await {
            Ok(notification) => Ok(notification),
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                Err(StreamError::Lagged { skipped })
            },
            Err(broadcast::error::RecvError::Closed) => {
                self.disconnected = true;
                Err(StreamError::Disconnected)
            },
        }
    }

    /// 非阻塞地批量取出通道中已累积的所有通知。
    pub fn drain_pending(&mut self) -> Vec<ClientNotification> {
        let mut items = Vec::new();
        if self.disconnected {
            return items;
        }
        loop {
            match self.rx.try_recv() {
                Ok(event) => items.push(event),
                Err(broadcast::error::TryRecvError::Empty) => break,
                Err(broadcast::error::TryRecvError::Closed) => {
                    self.disconnected = true;
                    break;
                },
                Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                    self.lagged = Some(skipped);
                    break;
                },
            }
        }
        items
    }
}

#[derive(Debug, Clone)]
enum BootstrapState<T> {
    Starting,
    Ready(T),
    Failed(String),
}

struct RunningServer {
    server_app: Arc<bootstrap::ServerApp>,
    event_forwarder: tokio::task::JoinHandle<()>,
    _ready_tx: watch::Sender<BootstrapState<Arc<bootstrap::ServerApp>>>,
}

/// 进程内服务端宿主句柄，直接调用 `ServerApp` 处理命令并广播服务端通知。
pub struct InProcessClient {
    event_tx: broadcast::Sender<ClientNotification>,
    ready_rx: watch::Receiver<BootstrapState<Arc<bootstrap::ServerApp>>>,
    bootstrap_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<Option<RunningServer>>>>,
}

impl InProcessClient {
    /// 启动后台引导任务并返回进程内客户端句柄。
    pub fn start_with(bootstrap_opts: bootstrap::BootstrapOptions) -> Self {
        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let (ready_tx, ready_rx) = watch::channel(BootstrapState::Starting);
        let tx = event_tx.clone();

        let bootstrap_task = tokio::spawn(async move {
            let runtime = match bootstrap::bootstrap_with(bootstrap_opts).await {
                Ok(rt) => Arc::new(rt),
                Err(error) => {
                    let message = error.to_string();
                    let _ = ready_tx.send(BootstrapState::Failed(message.clone()));
                    let _ = tx.send(ClientNotification::Error {
                        code: -32603,
                        message,
                    });
                    return None;
                },
            };

            let server_app = bootstrap::ServerApp::new(runtime);
            server_app.initialize().await;
            let mut notifications = server_app.event_bus().subscribe_all_notifications();
            let event_forwarder = tokio::spawn(async move {
                loop {
                    match notifications.recv().await {
                        Ok(notification) => {
                            let _ = tx.send(notification);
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
            let _ = ready_tx.send(BootstrapState::Ready(Arc::clone(&server_app)));
            Some(RunningServer {
                server_app,
                event_forwarder,
                _ready_tx: ready_tx,
            })
        });

        Self {
            event_tx,
            ready_rx,
            bootstrap_task: tokio::sync::Mutex::new(Some(bootstrap_task)),
        }
    }

    /// 订阅服务端通知流；可在引导完成前调用以确保不丢失引导错误或早期通知。
    pub fn subscribe_events(&self) -> NotificationStream {
        NotificationStream::new(self.event_tx.subscribe())
    }

    /// 等待服务端就绪后直接通过 `CommandHandle` 分发命令。
    pub async fn send_command(&self, command: ClientCommand) -> Result<(), ClientError> {
        let server_app = self.wait_for_server_app().await?;
        if let Err(e) = server_app.command_handle().handle(command).await {
            if matches!(e, HandlerError::ActorUnavailable) {
                let err = TransportError::Connection("command actor closed".into());
                return Err(ClientError::Transport(err));
            }
            // CommandHandler 内部已将错误通知广播给客户端，此处只做日志记录。
            tracing::error!("Command handler error: {e}");
        }
        Ok(())
    }

    /// 创建新的根会话并返回会话 ID。
    pub async fn create_session(&self, working_dir: &str) -> Result<String, ClientError> {
        let mut rx = self.event_tx.subscribe();
        self.send_command(ClientCommand::CreateSession {
            working_dir: working_dir.into(),
        })
        .await?;
        loop {
            match rx.recv().await {
                Ok(ClientNotification::Event(event)) => {
                    if matches!(
                        &event.payload,
                        EventPayload::Durable(DurableEventPayload::SessionStarted(started))
                            if started.parent.is_none()
                    ) {
                        return Ok(event.session_id.into_string());
                    }
                },
                Ok(ClientNotification::Error { message, .. }) => {
                    return Err(ClientError::Server(message));
                },
                Ok(_) => {},
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    return Err(ClientError::StreamLagged { skipped });
                },
                Err(broadcast::error::RecvError::Closed) => {
                    return Err(ClientError::StreamDisconnected);
                },
            }
        }
    }

    /// 中止当前活跃轮次。
    pub async fn abort(&self) -> Result<(), ClientError> {
        self.send_command(ClientCommand::Abort).await
    }

    /// 等待后台服务器完成优雅停机（含扩展关闭与事件刷盘）。
    pub async fn shutdown(&self) {
        let bootstrap_task = self.bootstrap_task.lock().await.take();
        let Some(bootstrap_task) = bootstrap_task else {
            return;
        };
        match bootstrap_task.await {
            Ok(Some(running)) => {
                running.server_app.shutdown().await;
                running.event_forwarder.abort();
                let _ = running.event_forwarder.await;
            },
            Ok(None) => {},
            Err(error) => {
                tracing::warn!(%error, "in-process bootstrap task panicked during shutdown");
            },
        }
    }

    async fn wait_for_server_app(&self) -> Result<Arc<bootstrap::ServerApp>, TransportError> {
        wait_for_bootstrap_ready(self.ready_rx.clone()).await
    }
}

async fn wait_for_bootstrap_ready<T: Clone>(
    mut ready_rx: watch::Receiver<BootstrapState<T>>,
) -> Result<T, TransportError> {
    loop {
        match &*ready_rx.borrow_and_update() {
            BootstrapState::Ready(value) => return Ok(value.clone()),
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

#[cfg(test)]
mod tests {
    use astrcode_core::{
        event::{DurableEvent, DurableEventPayload, Event, StoredEvent},
        types::SessionId,
    };

    use super::*;

    #[tokio::test]
    async fn wait_for_bootstrap_ready_returns_bootstrap_failure() {
        let (ready_tx, ready_rx) = watch::channel(BootstrapState::<()>::Starting);
        ready_tx
            .send(BootstrapState::Failed("bad config".into()))
            .unwrap();

        let error = wait_for_bootstrap_ready(ready_rx).await.unwrap_err();

        assert!(error.to_string().contains("server bootstrap failed"));
        assert!(error.to_string().contains("bad config"));
    }

    #[tokio::test]
    async fn wait_for_bootstrap_ready_accepts_ready_state() {
        let (_ready_tx, ready_rx) = watch::channel(BootstrapState::Ready("ready"));

        let state = wait_for_bootstrap_ready(ready_rx).await.unwrap();
        assert_eq!(state, "ready");
    }

    #[tokio::test]
    async fn wait_for_bootstrap_ready_reports_closed_sender() {
        let (ready_tx, ready_rx) = watch::channel(BootstrapState::<()>::Starting);
        drop(ready_tx);

        let error = wait_for_bootstrap_ready(ready_rx).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("server task ended before bootstrap completed")
        );
    }

    #[tokio::test]
    async fn notification_stream_recv_returns_events() {
        let (tx, rx) = broadcast::channel::<ClientNotification>(1);
        let mut stream = NotificationStream::new(rx);

        let session_id = SessionId::new("s1");
        let payload = DurableEventPayload::TurnStarted;
        let durable = DurableEvent::session(session_id.clone(), payload);
        let event = Event::from(StoredEvent::new(1, durable));
        tx.send(ClientNotification::Event(event)).unwrap();

        let received = stream.recv().await.unwrap();
        match received {
            ClientNotification::Event(e) => assert_eq!(e.session_id, session_id),
            _ => panic!("expected Event notification"),
        }
    }

    #[tokio::test]
    async fn notification_stream_recv_returns_disconnected() {
        let (tx, rx) = broadcast::channel::<ClientNotification>(1);
        drop(tx);
        let mut stream = NotificationStream::new(rx);

        let err = stream.recv().await.unwrap_err();
        assert!(matches!(err, StreamError::Disconnected));
    }

    #[tokio::test]
    async fn notification_stream_drain_pending_collects_buffered() {
        let (tx, rx) = broadcast::channel::<ClientNotification>(2);
        let mut stream = NotificationStream::new(rx);

        let notification = ClientNotification::ExtensionRegistryChanged;
        tx.send(notification.clone()).unwrap();
        tx.send(notification).unwrap();
        drop(tx);

        let items = stream.drain_pending();
        assert_eq!(items.len(), 2);
        assert!(matches!(
            stream.recv().await,
            Err(StreamError::Disconnected)
        ));
    }

    #[tokio::test]
    async fn notification_stream_reports_lag_after_drain() {
        let (tx, rx) = broadcast::channel::<ClientNotification>(1);
        let mut stream = NotificationStream::new(rx);

        tx.send(ClientNotification::ExtensionRegistryChanged)
            .unwrap();
        tx.send(ClientNotification::ExtensionRegistryChanged)
            .unwrap();

        assert!(stream.drain_pending().is_empty());
        assert!(matches!(
            stream.recv().await,
            Err(StreamError::Lagged { skipped: 1 })
        ));
    }

    #[tokio::test]
    async fn notification_stream_recv_reports_lag() {
        let (tx, rx) = broadcast::channel::<ClientNotification>(1);
        let mut stream = NotificationStream::new(rx);

        tx.send(ClientNotification::ExtensionRegistryChanged)
            .unwrap();
        tx.send(ClientNotification::ExtensionRegistryChanged)
            .unwrap();

        assert!(matches!(
            stream.recv().await,
            Err(StreamError::Lagged { skipped: 1 })
        ));
    }
}
