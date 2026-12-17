//! Turn 内事件组装与扩展 ingress。
//!
//! durable/live 最终都进入 session 级有序发布管线；projection 始终从 storage 的唯一
//! 实例读取，不在 turn 内维护第二份可变副本。
//!
//! ## 事件 ingress
//!
//! Hook / 工具侧通过 [`TurnEventSender`] 非阻塞 `send`；单 FIFO worker 串行桥接到 async
//! publisher。工具执行结束后 [`TurnEventSender::flush`] 保证此前入队事件已处理。

use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use astrcode_core::{
    event::{
        DurableEventPayload, EventDeliveryReceipt, EventPayload, EventPublisher, EventSendError,
        LiveEventPayload,
    },
    types::TurnId,
};
use astrcode_session_projection::SessionReadModel;
use tokio::sync::{mpsc, oneshot};

use crate::{
    StoredEventReceipt,
    payload::JSON_RPC_INTERNAL_ERROR,
    session::Session,
    turn_context::{TurnError, TurnEventTx},
};

const DURABLE_PUBLISH_MAX_ATTEMPTS: u32 = 3;
const DURABLE_PUBLISH_RETRY_BASE_MS: u64 = 50;
const TURN_EVENT_INGRESS_CAPACITY: usize = 256;

/// Turn 内统一的事件发布入口。
pub(crate) struct TurnEvents {
    session: Session,
    turn_id: TurnId,
    emitted_durable_error: AtomicBool,
    ingress_error: OnceLock<String>,
}

impl TurnEvents {
    pub(crate) fn new(session: Session, turn_id: TurnId) -> Self {
        Self {
            session,
            turn_id,
            emitted_durable_error: AtomicBool::new(false),
            ingress_error: OnceLock::new(),
        }
    }

    pub(crate) fn emitted_error(&self) -> bool {
        self.emitted_durable_error.load(Ordering::Relaxed)
    }

    fn record_ingress_error(&self, error: &TurnError) {
        if self.ingress_error.set(error.to_string()).is_err() {
            // first-wins：后续错误只记日志，避免覆盖首个根因。
            tracing::warn!(error = %error, "turn event ingress failed again after first error");
        }
    }

    fn ingress_result(&self) -> Result<(), TurnError> {
        match self.ingress_error.get() {
            Some(error) => Err(TurnError::EventIngress(error.clone())),
            None => Ok(()),
        }
    }

    /// 返回 storage 当前 projection 的快照。
    pub(crate) async fn snapshot_model(&self) -> Result<Arc<SessionReadModel>, TurnError> {
        self.session.read_model().await.map_err(TurnError::from)
    }

    pub(crate) fn turn_id(&self) -> &TurnId {
        &self.turn_id
    }

    /// 持久化失败统一收尾：发 live 错误事件后返回原始错误。
    fn durable_failed(publisher: &TurnEvents, error: TurnError) -> TurnError {
        publisher.live_error(JSON_RPC_INTERNAL_ERROR, error.to_string(), false);
        error
    }

    pub(crate) async fn durable(&self, payload: DurableEventPayload) -> Result<(), TurnError> {
        match self.persist_durable(payload).await {
            Ok(_) => Ok(()),
            Err(error) => Err(Self::durable_failed(self, error)),
        }
    }

    pub(crate) async fn durable_batch(
        &self,
        payloads: Vec<DurableEventPayload>,
    ) -> Result<(), TurnError> {
        match self.try_durable_batch(payloads).await {
            Ok(()) => Ok(()),
            Err(error) => Err(Self::durable_failed(self, error)),
        }
    }

    /// 尝试批量落盘但不发 live 错误事件，供调用方在失败后回退到逐条 `durable` 提交。
    pub(crate) async fn try_durable_batch(
        &self,
        payloads: Vec<DurableEventPayload>,
    ) -> Result<(), TurnError> {
        if payloads.is_empty() {
            return Ok(());
        }
        self.session
            .emit_durable_batch(Some(&self.turn_id), payloads)
            .await
            .map(|_| ())
            .map_err(TurnError::from)
    }

    pub(crate) async fn sync_durable_events(&self) -> Result<(), TurnError> {
        self.session
            .sync_durable_events()
            .await
            .map_err(TurnError::from)
    }

    async fn persist_durable(
        &self,
        payload: DurableEventPayload,
    ) -> Result<StoredEventReceipt, TurnError> {
        self.session
            .emit_durable(Some(&self.turn_id), payload)
            .await
            .map_err(TurnError::from)
    }

    pub(crate) fn live(&self, payload: LiveEventPayload) {
        self.session.emit_live(Some(&self.turn_id), payload);
    }

    /// 持久化错误事件，并标记 `emitted_error`（供 `drive_agent` 避免重复持久化）。
    pub(crate) async fn durable_error(
        &self,
        code: i32,
        message: String,
        recoverable: bool,
    ) -> Result<(), TurnError> {
        self.durable(DurableEventPayload::ErrorOccurred {
            code,
            message,
            recoverable,
        })
        .await?;
        self.emitted_durable_error.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// 发送 live 错误事件。live 事件不会出现在后续 conversation snapshot 中，因此不能
    /// 标记 `emitted_error`，否则 turn finalizer 会跳过 durable ErrorOccurred。
    pub(crate) fn live_error(&self, code: i32, message: String, recoverable: bool) {
        self.live(LiveEventPayload::ErrorOccurred {
            code,
            message,
            recoverable,
        });
    }
}

async fn durable_with_retry(
    publisher: &TurnEvents,
    payload: DurableEventPayload,
) -> Result<StoredEventReceipt, TurnError> {
    for attempt in 1..=DURABLE_PUBLISH_MAX_ATTEMPTS {
        let attempt_payload = if attempt < DURABLE_PUBLISH_MAX_ATTEMPTS {
            payload.clone()
        } else {
            return match publisher.persist_durable(payload).await {
                Ok(stored) => Ok(stored),
                Err(error) => {
                    tracing::error!(
                        error = %error,
                        attempt,
                        "turn event ingress durable publish failed"
                    );
                    Err(TurnEvents::durable_failed(publisher, error))
                },
            };
        };
        match publisher.persist_durable(attempt_payload).await {
            Ok(stored) => return Ok(stored),
            Err(error) if durable_publish_error_is_retryable(&error) => {
                tracing::warn!(
                    error = %error,
                    attempt,
                    max_attempts = DURABLE_PUBLISH_MAX_ATTEMPTS,
                    "turn event ingress durable publish failed, retrying"
                );
                tokio::time::sleep(std::time::Duration::from_millis(
                    DURABLE_PUBLISH_RETRY_BASE_MS * u64::from(attempt),
                ))
                .await;
            },
            Err(error) => {
                tracing::error!(
                    error = %error,
                    attempt,
                    "turn event ingress durable publish failed"
                );
                return Err(TurnEvents::durable_failed(publisher, error));
            },
        }
    }
    // `DURABLE_PUBLISH_MAX_ATTEMPTS >= 1`，最后一次尝试必定在循环内 return。
    Err(TurnEvents::durable_failed(
        publisher,
        TurnError::EventIngress("durable publish retry loop exited unexpectedly".into()),
    ))
}

fn durable_publish_error_is_retryable(error: &TurnError) -> bool {
    matches!(error, TurnError::Session(error) if error.is_retryable())
}

async fn dispatch_payload(
    publisher: &TurnEvents,
    payload: EventPayload,
) -> Result<EventDeliveryReceipt, TurnError> {
    match payload {
        EventPayload::Durable(payload) => {
            let receipt = durable_with_retry(publisher, payload).await?;
            Ok(EventDeliveryReceipt::Persisted {
                event_id: receipt.id,
                seq: receipt.seq,
            })
        },
        EventPayload::Live(payload) => {
            publisher.live(payload);
            Ok(EventDeliveryReceipt::Accepted)
        },
    }
}

/// Turn 内 hook / 工具侧的事件入口：clone 后非阻塞 `send`，需要落盘时 `flush`。
#[derive(Clone)]
pub(crate) struct TurnEventSender {
    command_tx: mpsc::Sender<IngressCommand>,
    event_tx: TurnEventTx,
    publisher: Arc<TurnEvents>,
    in_flight: Arc<AtomicUsize>,
}

impl TurnEventSender {
    pub(crate) fn event_tx(&self) -> TurnEventTx {
        self.event_tx.clone()
    }

    /// 直接发布瞬态 live 事件（不经由 ingress 队列），用于工具启动通知等无需与队列排队同步的场景。
    pub(crate) fn emit_live(&self, payload: LiveEventPayload) {
        self.publisher.live(payload);
    }

    /// 等待 ingress 队列中、本调用之前入队的 publish 全部处理完毕。
    pub(crate) async fn flush(&self) -> Result<(), TurnError> {
        // `in_flight` 在入队前 `AcqRel` 加一、在 worker 处理完毕并记录错误后 `AcqRel` 减一；
        // 归零意味着此刻之前入队的所有事件均已处理完毕，免去 oneshot 分配与任务切换。
        if self.in_flight.load(Ordering::Acquire) == 0 && !self.command_tx.is_closed() {
            return self.publisher.ingress_result();
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .command_tx
            .send(IngressCommand::Flush(ack_tx))
            .await
            .is_err()
        {
            return Err(TurnError::EventIngress(
                "turn event ingress is closed".into(),
            ));
        }
        ack_rx
            .await
            .map_err(|_| TurnError::EventIngress("turn event flush was dropped".into()))?;
        self.publisher.ingress_result()
    }
}

enum IngressCommand {
    Publish {
        payload: Box<EventPayload>,
        reply: Option<oneshot::Sender<Result<EventDeliveryReceipt, EventSendError>>>,
    },
    Flush(oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
}

struct TurnEventPublisher {
    command_tx: mpsc::Sender<IngressCommand>,
    in_flight: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl EventPublisher for TurnEventPublisher {
    // durable-in-try_send 与 session 路径（`crate::session_runtime` 的
    // `SessionScopedEventPublisher`，直接拒绝 durable）语义不同：这里接受并入队，
    // 由 ingress worker 经 `dispatch_payload` 持久化。
    fn try_send(&self, payload: EventPayload) -> Result<(), EventSendError> {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        if let Err(error) = self.command_tx.try_send(IngressCommand::Publish {
            payload: Box::new(payload),
            reply: None,
        }) {
            self.in_flight.fetch_sub(1, Ordering::AcqRel);
            return Err(match error {
                mpsc::error::TrySendError::Full(_) => EventSendError::Full,
                mpsc::error::TrySendError::Closed(_) => EventSendError::Closed,
            });
        }
        Ok(())
    }

    async fn send_confirmed(
        &self,
        payload: EventPayload,
    ) -> Result<EventDeliveryReceipt, EventSendError> {
        let permit = self
            .command_tx
            .reserve()
            .await
            .map_err(|_| EventSendError::Closed)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        permit.send(IngressCommand::Publish {
            payload: Box::new(payload),
            reply: Some(reply_tx),
        });
        reply_rx.await.map_err(|_| EventSendError::Closed)?
    }
}

/// 单 FIFO worker：turn 内唯一的 hook/工具事件 ingress。
pub(crate) struct TurnEventIngress {
    command_tx: mpsc::Sender<IngressCommand>,
    worker: Option<tokio::task::JoinHandle<()>>,
    publisher: Arc<TurnEvents>,
}

impl Drop for TurnEventIngress {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            // 未经 `shutdown` 直接析构（如 turn task 被 force_kill 中止）时立即中止 worker，
            // 避免残留的 `TurnEventTx` 克隆导致后台任务泄漏。
            worker.abort();
        }
    }
}

impl TurnEventIngress {
    pub(crate) fn start(
        publisher: Arc<TurnEvents>,
        shared: &mut crate::turn_context::SharedTurnContext,
    ) -> Self {
        let (sender, ingress) = Self::start_worker(publisher);
        shared.turn_event_sender = Some(sender);
        ingress
    }

    fn start_worker(publisher: Arc<TurnEvents>) -> (TurnEventSender, Self) {
        let (command_tx, mut command_rx) = mpsc::channel(TURN_EVENT_INGRESS_CAPACITY);
        let in_flight = Arc::new(AtomicUsize::new(0));
        let event_tx = TurnEventTx::from_publisher(Arc::new(TurnEventPublisher {
            command_tx: command_tx.clone(),
            in_flight: Arc::clone(&in_flight),
        }));
        let sender = TurnEventSender {
            command_tx: command_tx.clone(),
            event_tx,
            publisher: Arc::clone(&publisher),
            in_flight: Arc::clone(&in_flight),
        };
        let publisher_for_worker = Arc::clone(&publisher);
        let in_flight_for_worker = in_flight;
        let worker = tokio::spawn(async move {
            tracing::debug!("turn event ingress worker started");
            let mut shutdown_ack = None;
            while let Some(command) = command_rx.recv().await {
                match command {
                    IngressCommand::Publish { payload, reply } => {
                        let result = dispatch_payload(&publisher_for_worker, *payload).await;
                        match reply {
                            Some(reply) => {
                                // `send_confirmed` 的错误由调用方显式接收处理，不污染整轮 turn；
                                // 与 `session_runtime.rs` 的 `map_event_publish_error` 互指：
                                // `TurnError` 不带 Closed/Full 语义，统一折叠为 PublishFailed。
                                let mapped = result.map_err(|error| {
                                    EventSendError::PublishFailed(error.to_string())
                                });
                                if let Err(Err(send_err)) = reply.send(mapped) {
                                    tracing::warn!(
                                        error = %send_err,
                                        "turn event send_confirmed caller dropped before observing error"
                                    );
                                }
                            },
                            None => {
                                if let Err(error) = &result {
                                    publisher_for_worker.record_ingress_error(error);
                                }
                            },
                        }
                        in_flight_for_worker.fetch_sub(1, Ordering::AcqRel);
                    },
                    IngressCommand::Flush(ack) => {
                        let _ = ack.send(());
                    },
                    IngressCommand::Shutdown(ack) => {
                        command_rx.close();
                        shutdown_ack = Some(ack);
                    },
                }
            }
            if let Some(ack) = shutdown_ack {
                let _ = ack.send(());
            }
            tracing::debug!("turn event ingress worker stopped");
        });
        (
            sender,
            Self {
                command_tx,
                worker: Some(worker),
                publisher,
            },
        )
    }

    pub(crate) async fn shutdown(
        self,
        shared: &mut crate::turn_context::SharedTurnContext,
    ) -> Result<(), TurnError> {
        shared.turn_event_sender = None;
        self.shutdown_worker().await
    }

    async fn shutdown_worker(mut self) -> Result<(), TurnError> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.command_tx
            .send(IngressCommand::Shutdown(ack_tx))
            .await
            .map_err(|_| TurnError::EventIngress("turn event ingress is closed".into()))?;
        ack_rx
            .await
            .map_err(|_| TurnError::EventIngress("turn event shutdown was dropped".into()))?;
        if let Some(worker) = self.worker.take() {
            worker
                .await
                .map_err(|error| TurnError::EventIngress(format!("worker panicked: {error}")))?;
        }
        self.publisher.ingress_result()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use astrcode_core::{
        event::{DurableEventPayload, EventPayload, LiveEventPayload},
        hooks::{
            HookInput, LifecycleEvent, PreToolUseAdmission, PreToolUsePayload,
            RuntimeLifecycleContext, RuntimePreToolUseContext,
        },
        runtime_ports::{RuntimePortError, TurnHooks},
        types::{new_session_id, new_turn_id},
        user_input::UserInput,
    };
    use astrcode_storage::{StorageError, in_memory::InMemoryEventStore};
    use tokio::sync::mpsc;

    use super::*;
    use crate::{
        SessionError,
        session::{Session, SessionCreateParams},
        session_event_sink::{SessionEventPublishError, SessionEventSink},
        session_runtime::SessionRuntimeState,
        session_runtime_services::SessionRuntimeServices,
        test_support::{ChannelObserver, test_runtime_services, test_runtime_services_with_hooks},
    };

    pub(crate) async fn test_session() -> Session {
        test_session_with_runtime_services(test_runtime_services()).await
    }

    async fn test_session_with_runtime_services(
        runtime_services: Arc<SessionRuntimeServices>,
    ) -> Session {
        let store: Arc<dyn astrcode_storage::SessionStore> = Arc::new(InMemoryEventStore::new());
        let session_id = new_session_id();
        let runtime = Arc::new(SessionRuntimeState::new(session_id, store));
        test_session_with_runtime(runtime_services, runtime).await
    }

    async fn test_session_with_runtime(
        runtime_services: Arc<SessionRuntimeServices>,
        runtime: Arc<SessionRuntimeState>,
    ) -> Session {
        Session::create_with_params(SessionCreateParams {
            working_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            model_id: "mock-model".into(),
            model_override: None,
            parent_session_id: None,
            tool_selection: None,
            source_extension: None,
            extra_system_prompt: None,
            initial_system_prompt: None,
            runtime,
            runtime_services,
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn durable_ingress_notifies_once_for_non_retryable_failure() {
        let retryable_error = TurnError::Session(SessionError::EventPublish(
            SessionEventPublishError::from(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "injected timeout",
            ))),
        ));
        assert!(durable_publish_error_is_retryable(&retryable_error));

        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let store = Arc::new(InMemoryEventStore::new());
        let runtime = Arc::new(SessionRuntimeState::new_with_event_sink(
            new_session_id(),
            store.clone(),
            Arc::new(SessionEventSink::new(ChannelObserver::new(events_tx))),
        ));
        let session = test_session_with_runtime(test_runtime_services(), runtime).await;
        while events_rx.try_recv().is_ok() {}

        let duplicate_session_started = session
            .runtime
            .store()
            .replay_events(session.id())
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .event
            .payload;
        let publisher = Arc::new(TurnEvents::new(session.clone(), new_turn_id()));
        let (sender, ingress) = TurnEventIngress::start_worker(publisher);
        sender
            .event_tx()
            .send(EventPayload::Durable(duplicate_session_started))
            .unwrap();
        assert!(sender.flush().await.is_err());
        drop(sender);
        assert!(ingress.shutdown_worker().await.is_err());
        session
            .runtime
            .event_sink()
            .sync(store, session.id())
            .await
            .unwrap();

        let mut live_error_count = 0;
        while let Ok(event) = events_rx.try_recv() {
            if matches!(
                event.payload,
                EventPayload::Live(LiveEventPayload::ErrorOccurred { .. })
            ) {
                live_error_count += 1;
            }
        }
        assert_eq!(live_error_count, 1);
    }

    #[tokio::test]
    async fn event_sender_reports_publication_and_admission_state() {
        let session = test_session().await;
        let publisher = Arc::new(TurnEvents::new(session.clone(), new_turn_id()));
        let (sender, ingress) = TurnEventIngress::start_worker(publisher);
        let live_receipt = sender
            .event_tx()
            .send_confirmed(EventPayload::Live(LiveEventPayload::CompactionStarted))
            .await
            .unwrap();
        assert!(matches!(live_receipt, EventDeliveryReceipt::Accepted));

        let receipt = sender
            .event_tx()
            .send_confirmed(EventPayload::Durable(DurableEventPayload::ErrorOccurred {
                code: 500,
                message: "durable receipt probe".into(),
                recoverable: true,
            }))
            .await
            .unwrap();
        let EventDeliveryReceipt::Persisted { event_id, seq } = receipt else {
            panic!("durable event must return a persisted receipt");
        };
        assert_eq!(seq, 1);

        let stored = session
            .runtime
            .store()
            .replay_events(session.id())
            .await
            .unwrap();
        assert!(stored.iter().any(|event| event.id == event_id));

        drop(sender);
        ingress.shutdown_worker().await.unwrap();

        let (command_tx, mut command_rx) = mpsc::channel(1);
        let publisher = TurnEventPublisher {
            command_tx: command_tx.clone(),
            in_flight: Arc::new(AtomicUsize::new(0)),
        };
        publisher
            .try_send(EventPayload::Live(LiveEventPayload::AgentRunStarted))
            .unwrap();
        assert_eq!(publisher.in_flight.load(Ordering::Acquire), 1);
        assert_eq!(
            publisher.try_send(EventPayload::Live(LiveEventPayload::AgentRunStarted)),
            Err(EventSendError::Full)
        );
        assert_eq!(publisher.in_flight.load(Ordering::Acquire), 1);

        // Cancelling send_confirmed while waiting on a full channel must not leak `in_flight`.
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(10),
            publisher.send_confirmed(EventPayload::Live(LiveEventPayload::AgentRunStarted)),
        )
        .await;
        assert!(cancelled.is_err());
        assert_eq!(publisher.in_flight.load(Ordering::Acquire), 1);

        command_rx.close();
        assert_eq!(
            publisher.try_send(EventPayload::Live(LiveEventPayload::AgentRunStarted)),
            Err(EventSendError::Closed)
        );
    }

    #[tokio::test]
    async fn aborted_turn_does_not_complete_when_tool_settlement_fails() {
        let session = test_session().await;
        let turn_id = new_turn_id();
        session
            .emit_durable(Some(&turn_id), DurableEventPayload::TurnStarted)
            .await
            .unwrap();
        session
            .emit_durable(
                Some(&turn_id),
                DurableEventPayload::ToolCallRequested {
                    provider_call_id: "call-abort".to_owned(),
                    call_id: astrcode_core::types::ToolCallId::new("call-abort"),
                    tool_name: "read".into(),
                    arguments: (serde_json::json!({"path": "README.md"})).to_string(),
                },
            )
            .await
            .unwrap();

        let store = session.runtime.store().clone();
        session
            .runtime
            .event_sink()
            .release(store.as_ref(), session.id())
            .await
            .unwrap();
        assert!(
            crate::finalize_aborted_turn(&session, &turn_id)
                .await
                .is_err()
        );

        let events = store.replay_events(session.id()).await.unwrap();
        assert!(
            events.iter().any(|event| matches!(
                event.payload,
                DurableEventPayload::ToolCallRequested { .. }
            ))
        );
        assert!(!events.iter().any(|event| matches!(
            event.payload,
            DurableEventPayload::ToolCallSettled { .. }
                | DurableEventPayload::TurnAbortedContext
                | DurableEventPayload::TurnEnded { .. }
        )));
    }

    #[tokio::test]
    async fn turn_completion_rejects_unsettled_durable_tool_calls() {
        let session = test_session().await;
        let turn_id = new_turn_id();
        session
            .emit_durable(Some(&turn_id), DurableEventPayload::TurnStarted)
            .await
            .unwrap();
        session
            .emit_durable(
                Some(&turn_id),
                DurableEventPayload::ToolCallRequested {
                    provider_call_id: "call-unsettled".to_owned(),
                    call_id: "call-unsettled".into(),
                    tool_name: "read".into(),
                    arguments: (serde_json::json!({"path": "README.md"})).to_string(),
                },
            )
            .await
            .unwrap();

        let error = crate::finalize_turn(
            &session,
            &turn_id,
            &crate::TurnFinalization {
                reason: astrcode_core::event::TurnEndReason::Completed {
                    finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                },
                pending_error: None,
                terminal_persisted: false,
            },
        )
        .await
        .unwrap_err();

        assert!(matches!(
            error,
            SessionError::UnsettledToolCalls { call_ids, .. }
                if call_ids.iter().any(|call_id| call_id.as_str() == "call-unsettled")
        ));
        let events = session
            .runtime
            .store()
            .replay_events(session.id())
            .await
            .unwrap();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.payload, DurableEventPayload::TurnEnded { .. }))
        );
    }

    struct EmitEventRuntime;

    #[async_trait::async_trait]
    impl TurnHooks for EmitEventRuntime {
        async fn emit_pre_tool_use(
            &self,
            ctx: RuntimePreToolUseContext,
        ) -> Result<PreToolUseAdmission, RuntimePortError> {
            let tx = ctx
                .call()
                .event_tx()
                .cloned()
                .ok_or_else(|| RuntimePortError::Internal("no turn event sender".into()))?;
            tx.send(EventPayload::Durable(DurableEventPayload::ErrorOccurred {
                code: 200,
                message: "emit.probe".into(),
                recoverable: true,
            }))
            .map_err(|_| RuntimePortError::Internal("turn event sender closed".into()))?;
            tx.send(EventPayload::Live(LiveEventPayload::CompactionStarted))
                .map_err(|_| RuntimePortError::Internal("turn event sender closed".into()))?;
            Ok(PreToolUseAdmission::Allow)
        }
    }

    struct FailTurnStartAndEmitOnEnd;

    #[async_trait::async_trait]
    impl TurnHooks for FailTurnStartAndEmitOnEnd {
        async fn emit_lifecycle(
            &self,
            event: LifecycleEvent,
            ctx: RuntimeLifecycleContext,
        ) -> Result<(), RuntimePortError> {
            match event {
                LifecycleEvent::TurnStart => Err(RuntimePortError::Internal(
                    "injected turn start failure".into(),
                )),
                LifecycleEvent::TurnEnd => {
                    let tx =
                        ctx.call().event_tx().cloned().ok_or_else(|| {
                            RuntimePortError::Internal("no turn event sender".into())
                        })?;
                    tx.send(EventPayload::Durable(DurableEventPayload::ErrorOccurred {
                        code: 500,
                        message: "turn.end.error".into(),
                        recoverable: true,
                    }))
                    .map_err(|_| RuntimePortError::Internal("turn event sender closed".into()))
                },
                _ => Ok(()),
            }
        }
    }

    #[tokio::test]
    async fn extension_event_bridge_delivers_hook_emit_to_store() {
        let session = test_session_with_runtime_services(test_runtime_services_with_hooks(
            Arc::new(EmitEventRuntime),
        ))
        .await;
        let runtime_services = session.runtime_services();

        let turn_id = new_turn_id();
        let publisher = Arc::new(TurnEvents::new(session.clone(), turn_id.clone()));
        let model = session.read_model().await.unwrap();
        let (runtime_generation, _) = runtime_services.pin_turn_generation().await.unwrap();
        let (llm, selection) = runtime_generation
            .resolve_session_llm(&model.identity)
            .unwrap();
        let mut tool_context = crate::tool_exec::TurnToolContext::for_turn(
            &session,
            &runtime_generation,
            model.identity.working_dir.clone(),
            llm,
            selection,
            turn_id,
            model.identity.tool_selection.clone(),
            session.session_store_dir().await.unwrap(),
            tokio_util::sync::CancellationToken::new(),
        );
        let ingress = TurnEventIngress::start(Arc::clone(&publisher), &mut tool_context.shared);

        let call = tool_context.shared.hook_call_context();
        let ctx = HookInput::new(
            call,
            PreToolUsePayload::new(
                "call-1".into(),
                "any",
                serde_json::json!({}),
                tool_context.shared.approval_mode,
                vec![],
            ),
        );
        runtime_services
            .pin_extension_view()
            .await
            .unwrap()
            .turn_hooks()
            .emit_pre_tool_use(ctx)
            .await
            .unwrap();

        ingress.shutdown(&mut tool_context.shared).await.unwrap();

        let events = session
            .runtime
            .store()
            .replay_events(session.id())
            .await
            .unwrap();
        assert!(events.iter().any(|e| matches!(
            &e.payload,
            DurableEventPayload::ErrorOccurred { message, .. } if message == "emit.probe"
        )));
        assert!(
            !events
                .iter()
                .any(|e| matches!(&e.payload, DurableEventPayload::LegacyCustomEvent(_)))
        );
    }

    #[tokio::test]
    async fn failed_turn_end_hook_can_publish_before_event_bridge_shutdown() {
        let session = test_session_with_runtime_services(test_runtime_services_with_hooks(
            Arc::new(FailTurnStartAndEmitOnEnd),
        ))
        .await;
        let turn_id = new_turn_id();

        let handle = session
            .submit(UserInput::text_only("trigger failure"), turn_id, None)
            .await
            .unwrap();
        let result = handle.wait().await.unwrap();
        assert!(result.output.is_err());

        let events = session
            .runtime
            .store()
            .replay_events(session.id())
            .await
            .unwrap();
        assert!(events.iter().any(|event| matches!(
            &event.payload,
            DurableEventPayload::ErrorOccurred { message, .. } if message == "turn.end.error"
        )));
    }

    /// 模拟并行工具经同一 ingress 发 durable 并 flush。
    #[tokio::test]
    async fn parallel_tool_senders_flush_and_shutdown_with_retained_tx() {
        use std::time::Duration;

        use astrcode_core::types::new_message_id;

        let session = test_session().await;
        let publisher = Arc::new(TurnEvents::new(session.clone(), new_turn_id()));

        let (sender, mut ingress) = TurnEventIngress::start_worker(Arc::clone(&publisher));
        let retained_tx = sender.event_tx();

        let mut workers = Vec::new();
        for index in 0..8 {
            let sender = sender.clone();
            workers.push(tokio::spawn(async move {
                let tx = sender.event_tx();
                tx.send(EventPayload::Durable(DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: format!("parallel-{index}"),
                    attachments: vec![],
                    accepted_seq: None,
                }))
                .unwrap();
                sender.flush().await.unwrap();
            }));
        }

        for worker in workers {
            worker.await.unwrap();
        }
        retained_tx
            .send(EventPayload::Durable(DurableEventPayload::UserMessage {
                message_id: new_message_id(),
                text: "shutdown-drain".into(),
                attachments: vec![],
                accepted_seq: None,
            }))
            .unwrap();
        let (shutdown_ack_tx, shutdown_ack_rx) = oneshot::channel();
        ingress
            .command_tx
            .send(IngressCommand::Shutdown(shutdown_ack_tx))
            .await
            .unwrap();
        drop(sender);
        tokio::time::timeout(Duration::from_secs(5), shutdown_ack_rx)
            .await
            .expect("parallel ingress flush timed out")
            .unwrap();
        ingress.worker.take().unwrap().await.unwrap();
        ingress.publisher.ingress_result().unwrap();
        assert!(
            retained_tx
                .send(EventPayload::Live(LiveEventPayload::AgentRunStarted))
                .is_err()
        );

        let events = session
            .runtime
            .store()
            .replay_events(session.id())
            .await
            .unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| {
                    matches!(event.payload, DurableEventPayload::UserMessage { .. })
                })
                .count(),
            9
        );
    }

    #[tokio::test]
    async fn send_confirmed_error_does_not_poison_turn_ingress_and_drop_aborts_worker() {
        let session = test_session().await;
        let duplicate_session_started = session
            .runtime
            .store()
            .replay_events(session.id())
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .event
            .payload;
        let publisher = Arc::new(TurnEvents::new(session.clone(), new_turn_id()));
        let (sender, ingress) = TurnEventIngress::start_worker(publisher);

        let send_error = sender
            .event_tx()
            .send_confirmed(EventPayload::Durable(duplicate_session_started))
            .await
            .unwrap_err();
        assert!(matches!(send_error, EventSendError::PublishFailed(_)));

        // Caller observed the send_confirmed error directly; turn ingress must remain healthy.
        sender.flush().await.unwrap();
        drop(sender);
        ingress.shutdown_worker().await.unwrap();

        // Dropping TurnEventIngress without shutdown must abort the worker even if a sender clone
        // outlives it.
        let publisher = Arc::new(TurnEvents::new(session, new_turn_id()));
        let (sender, ingress) = TurnEventIngress::start_worker(publisher);
        let leaked_tx = sender.event_tx();
        drop(sender);
        drop(ingress);
        tokio::task::yield_now().await;
        assert_eq!(
            leaked_tx
                .send_confirmed(EventPayload::Live(LiveEventPayload::AgentRunStarted))
                .await,
            Err(EventSendError::Closed)
        );
    }
}
