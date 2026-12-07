//! 进程内运行时宿主句柄 —— CLI 直连 `astrcode-runtime` 的 `SessionCommandService` 与
//! `RuntimeEventBus`。
//!
//! 引导阶段在后台任务中异步执行，使 TUI 能在引导完成前立即进入原始终端模式并绘制首帧；
//! 引导就绪后直接通过 `SessionCommandService` 执行会话命令，并订阅 `RuntimeEventBus` 全量通知流。

use std::sync::Arc;

use astrcode_runtime::{
    BootstrapOptions, HandlerError, RuntimeApp, RuntimeNotification, SessionCommandService,
    bootstrap_with,
};
use tokio::sync::{broadcast, watch};

const EVENT_CHANNEL_CAPACITY: usize = 1024;

/// 进程内运行时通知流中的元素。
#[derive(Debug, Clone)]
pub(crate) enum RuntimeStreamEvent {
    Notification(Arc<RuntimeNotification>),
    BootstrapError(String),
}

/// 进程内运行时客户端操作可能产生的错误。
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClientError {
    #[error("Runtime bootstrap failed: {0}")]
    Bootstrap(String),
    #[error(transparent)]
    Command(#[from] HandlerError),
}

/// 事件流错误类型。
#[derive(Debug, thiserror::Error)]
pub(crate) enum StreamError {
    #[error("Stream disconnected")]
    Disconnected,
    #[error("Stream lagged and skipped {skipped} notifications")]
    Lagged { skipped: u64 },
}

/// 运行时通知流的订阅接收器。
pub(crate) struct NotificationStream {
    rx: broadcast::Receiver<RuntimeStreamEvent>,
    disconnected: bool,
    lagged: Option<u64>,
}

impl NotificationStream {
    fn new(rx: broadcast::Receiver<RuntimeStreamEvent>) -> Self {
        Self {
            rx,
            disconnected: false,
            lagged: None,
        }
    }

    /// 异步接收下一条通知。
    pub(crate) async fn recv(&mut self) -> Result<RuntimeStreamEvent, StreamError> {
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
    pub(crate) fn drain_pending(&mut self) -> Vec<RuntimeStreamEvent> {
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

struct RunningRuntime {
    runtime_app: Arc<RuntimeApp>,
    event_forwarder: tokio::task::JoinHandle<()>,
    _ready_tx: watch::Sender<BootstrapState<Arc<RuntimeApp>>>,
}

/// 进程内运行时宿主句柄，直接持有 `RuntimeApp` 并向 CLI 暴露 `SessionCommandService` 与通知流。
pub(crate) struct InProcessRuntime {
    event_tx: broadcast::Sender<RuntimeStreamEvent>,
    ready_rx: watch::Receiver<BootstrapState<Arc<RuntimeApp>>>,
    bootstrap_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<Option<RunningRuntime>>>>,
}

impl InProcessRuntime {
    /// 启动后台引导任务并返回进程内运行时句柄。
    pub(crate) fn start_with(bootstrap_opts: BootstrapOptions) -> Self {
        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let (ready_tx, ready_rx) = watch::channel(BootstrapState::Starting);
        let tx = event_tx.clone();

        let bootstrap_task = tokio::spawn(async move {
            let runtime = match bootstrap_with(bootstrap_opts).await {
                Ok(rt) => Arc::new(rt),
                Err(error) => {
                    let message = error.to_string();
                    let _ = ready_tx.send(BootstrapState::Failed(message.clone()));
                    let _ = tx.send(RuntimeStreamEvent::BootstrapError(message));
                    return None;
                },
            };

            let runtime_app = RuntimeApp::new(runtime);
            runtime_app.initialize().await;
            let mut notifications = runtime_app.event_bus().subscribe_all_notifications();
            let event_forwarder = tokio::spawn(async move {
                loop {
                    match notifications.recv().await {
                        Ok(notification) => {
                            let _ = tx.send(RuntimeStreamEvent::Notification(notification));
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
            let _ = ready_tx.send(BootstrapState::Ready(Arc::clone(&runtime_app)));
            Some(RunningRuntime {
                runtime_app,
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

    /// 订阅运行时通知流；可在引导完成前调用以确保不丢失引导错误或早期通知。
    pub(crate) fn subscribe_events(&self) -> NotificationStream {
        NotificationStream::new(self.event_tx.subscribe())
    }

    /// 等待运行时就绪后返回无协议 `SessionCommandService`。
    pub(crate) async fn session_commands(&self) -> Result<SessionCommandService, ClientError> {
        let app = wait_for_bootstrap_ready(self.ready_rx.clone()).await?;
        Ok(app.session_commands().clone())
    }

    /// 等待后台运行时完成优雅停机（含扩展关闭与事件刷盘）。
    pub(crate) async fn shutdown(&self) {
        let bootstrap_task = self.bootstrap_task.lock().await.take();
        let Some(bootstrap_task) = bootstrap_task else {
            return;
        };
        match bootstrap_task.await {
            Ok(Some(running)) => {
                running.runtime_app.shutdown().await;
                running.event_forwarder.abort();
                let _ = running.event_forwarder.await;
            },
            Ok(None) => {},
            Err(error) => {
                tracing::warn!(%error, "in-process bootstrap task panicked during shutdown");
            },
        }
    }
}

async fn wait_for_bootstrap_ready<T: Clone>(
    mut ready_rx: watch::Receiver<BootstrapState<T>>,
) -> Result<T, ClientError> {
    loop {
        match &*ready_rx.borrow_and_update() {
            BootstrapState::Ready(value) => return Ok(value.clone()),
            BootstrapState::Failed(message) => {
                return Err(ClientError::Bootstrap(message.clone()));
            },
            BootstrapState::Starting => {},
        }

        if ready_rx.changed().await.is_err() {
            return Err(ClientError::Bootstrap(
                "runtime task ended before bootstrap completed".into(),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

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

        assert!(error.to_string().contains("Runtime bootstrap failed"));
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
                .contains("runtime task ended before bootstrap completed")
        );
    }

    #[tokio::test]
    async fn notification_stream_recv_returns_events() {
        let (tx, rx) = broadcast::channel::<RuntimeStreamEvent>(1);
        let mut stream = NotificationStream::new(rx);

        let session_id = SessionId::new("s1");
        let payload = DurableEventPayload::TurnStarted;
        let durable = DurableEvent::session(session_id.clone(), payload);
        let event = Arc::new(Event::from(StoredEvent::new(1, durable)));
        tx.send(RuntimeStreamEvent::Notification(Arc::new(
            RuntimeNotification::Event(event),
        )))
        .unwrap();

        let received = stream.recv().await.unwrap();
        match received {
            RuntimeStreamEvent::Notification(notification) => match notification.as_ref() {
                RuntimeNotification::Event(e) => {
                    assert_eq!(e.session_id, session_id);
                },
                _ => panic!("expected Event notification"),
            },
            _ => panic!("expected Event notification"),
        }
    }

    #[tokio::test]
    async fn notification_stream_recv_returns_disconnected() {
        let (tx, rx) = broadcast::channel::<RuntimeStreamEvent>(1);
        drop(tx);
        let mut stream = NotificationStream::new(rx);

        let err = stream.recv().await.unwrap_err();
        assert!(matches!(err, StreamError::Disconnected));
    }

    #[tokio::test]
    async fn notification_stream_drain_pending_collects_buffered() {
        let (tx, rx) = broadcast::channel::<RuntimeStreamEvent>(2);
        let mut stream = NotificationStream::new(rx);

        let notification = RuntimeStreamEvent::Notification(Arc::new(
            RuntimeNotification::ExtensionRegistryChanged,
        ));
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
        let (tx, rx) = broadcast::channel::<RuntimeStreamEvent>(1);
        let mut stream = NotificationStream::new(rx);

        let notification = RuntimeStreamEvent::Notification(Arc::new(
            RuntimeNotification::ExtensionRegistryChanged,
        ));
        tx.send(notification.clone()).unwrap();
        tx.send(notification).unwrap();

        assert!(stream.drain_pending().is_empty());
        assert!(matches!(
            stream.recv().await,
            Err(StreamError::Lagged { skipped: 1 })
        ));
    }

    #[tokio::test]
    async fn notification_stream_recv_reports_lag() {
        let (tx, rx) = broadcast::channel::<RuntimeStreamEvent>(1);
        let mut stream = NotificationStream::new(rx);

        let notification = RuntimeStreamEvent::Notification(Arc::new(
            RuntimeNotification::ExtensionRegistryChanged,
        ));
        tx.send(notification.clone()).unwrap();
        tx.send(notification).unwrap();

        assert!(matches!(
            stream.recv().await,
            Err(StreamError::Lagged { skipped: 1 })
        ));
    }
}
