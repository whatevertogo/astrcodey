//! Shared ordered publication for all session events.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use astrcode_core::{
    event::{DurableEvent, Event, LiveEvent, StoredEvent},
    types::{EventId, SessionId},
};
use astrcode_storage::{SessionEventJournal, StorageError};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};

use crate::perf_snapshot;

const EVENT_PUBLISH_CAPACITY: usize = 1024;
const MAX_DURABLE_BATCH_SIZE: usize = 32;

/// 持久化事件成功入账后的轻量回执（仅保留 seq 与 id，避免把完整载荷回传并克隆）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEventReceipt {
    pub seq: u64,
    pub id: EventId,
}

pub trait SessionEventObserver: Send + Sync {
    fn publish(&self, event: Arc<Event>);
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum SessionEventPublishError {
    #[error("session event publisher is closed")]
    Closed,
    #[error("session event publisher task failed: {0}")]
    Task(String),
    #[error("session event publication is already deferred for {session_id}")]
    AlreadyDeferred { session_id: SessionId },
    #[error(transparent)]
    Storage(Arc<StorageError>),
}

impl From<StorageError> for SessionEventPublishError {
    fn from(error: StorageError) -> Self {
        Self::Storage(Arc::new(error))
    }
}

impl SessionEventPublishError {
    /// 错误是否属于临时性存储故障，调用方可重试。
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Storage(error) => error.is_retryable(),
            _ => false,
        }
    }

    pub(crate) fn uncertain_through_seq(&self) -> Option<u64> {
        match self {
            Self::Storage(error) => error.uncertain_through_seq(),
            _ => None,
        }
    }
}

pub struct SessionEventSink {
    publication: Arc<PublicationState>,
    state: Mutex<SinkState>,
}

struct DeferredEntry {
    token: u64,
    events: Vec<Arc<Event>>,
}

struct PublicationState {
    observer: Arc<dyn SessionEventObserver>,
    next_defer_token: std::sync::atomic::AtomicU64,
    deferred: Mutex<HashMap<SessionId, DeferredEntry>>,
}

impl SessionEventObserver for PublicationState {
    fn publish(&self, event: Arc<Event>) {
        let mut deferred = self.deferred.lock();
        if let Some(entry) = deferred.get_mut(&event.session_id) {
            entry.events.push(event);
            return;
        }
        drop(deferred);
        self.observer.publish(event);
    }
}

pub struct SessionEventPublicationGuard {
    publication: Arc<PublicationState>,
    session_id: SessionId,
    token: u64,
    finished: bool,
}

impl SessionEventPublicationGuard {
    pub fn commit(mut self) {
        self.publication
            .commit_deferred(&self.session_id, self.token);
        self.finished = true;
    }
}

impl Drop for SessionEventPublicationGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.publication
                .discard_deferred(&self.session_id, self.token);
        }
    }
}

impl PublicationState {
    /// 提交 defer 期间收集的事件，按入队顺序发布。
    ///
    /// 竞态说明：发布循环在**释放 `deferred` 锁**之后才向 observer 派发事件，期间
    /// 同一 session 的新事件可能再次被 `publish` 路由进 defer 表（`deferred.get_mut` 命中），
    /// 因此必须回环重取，直到表中不再是本 guard 的 `token`（新的 defer 抢占）或取空移除。
    fn commit_deferred(&self, session_id: &SessionId, token: u64) {
        loop {
            let mut deferred = self.deferred.lock();
            let Some(current) = deferred.get_mut(session_id) else {
                return;
            };
            if current.token != token {
                return;
            }

            let pending = std::mem::take(&mut current.events);
            if pending.is_empty() {
                deferred.remove(session_id);
                return;
            }
            drop(deferred);
            for event in pending {
                self.observer.publish(event);
            }
        }
    }

    /// 丢弃 defer 期间收集的事件（guard 析构时），不向 observer 发布。
    fn discard_deferred(&self, session_id: &SessionId, token: u64) {
        let mut deferred = self.deferred.lock();
        let Some(current) = deferred.get(session_id) else {
            return;
        };
        if current.token != token {
            return;
        }
        deferred.remove(session_id);
    }
}

/// Sink 级状态。session 生命周期与 lane 的对应关系是隐式三态，必须配对维护：
/// - active + 有 lane：正常发布；
/// - inactive（`release` 后）：`lanes` 中移除、`inactive_sessions` 记录，`lane()` 拒绝重建；
/// - active + 无 lane（`activate` 后、首次发布前）：`lane()` 懒重建。
#[derive(Default)]
struct SinkState {
    closed: bool,
    inactive_sessions: HashSet<SessionId>,
    lanes: HashMap<SessionId, Arc<SessionEventLane>>,
}

impl SessionEventSink {
    pub fn new(observer: Arc<dyn SessionEventObserver>) -> Self {
        Self {
            publication: Arc::new(PublicationState {
                observer,
                next_defer_token: std::sync::atomic::AtomicU64::new(1),
                deferred: Mutex::new(HashMap::new()),
            }),
            state: Mutex::new(SinkState::default()),
        }
    }

    pub fn defer_publication(
        &self,
        session_id: SessionId,
    ) -> Result<SessionEventPublicationGuard, SessionEventPublishError> {
        let token = self
            .publication
            .next_defer_token
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut deferred = self.publication.deferred.lock();
        if deferred.contains_key(&session_id) {
            return Err(SessionEventPublishError::AlreadyDeferred { session_id });
        }
        deferred.insert(
            session_id.clone(),
            DeferredEntry {
                token,
                events: Vec::new(),
            },
        );
        Ok(SessionEventPublicationGuard {
            publication: Arc::clone(&self.publication),
            session_id,
            token,
            finished: false,
        })
    }

    fn lane(
        &self,
        session_id: &SessionId,
        journal: Arc<dyn SessionEventJournal>,
    ) -> Result<Arc<SessionEventLane>, SessionEventPublishError> {
        let mut state = self.state.lock();
        if state.closed || state.inactive_sessions.contains(session_id) {
            return Err(SessionEventPublishError::Closed);
        }
        if let Some(existing) = state.lanes.get(session_id) {
            return Ok(Arc::clone(existing));
        }
        let observer: Arc<dyn SessionEventObserver> = self.publication.clone();
        let lane = Arc::new(SessionEventLane::start(
            session_id.clone(),
            journal,
            observer,
        ));
        state.lanes.insert(session_id.clone(), Arc::clone(&lane));
        Ok(lane)
    }

    pub fn activate(&self, session_id: &SessionId) -> Result<(), SessionEventPublishError> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(SessionEventPublishError::Closed);
        }
        state.inactive_sessions.remove(session_id);
        Ok(())
    }

    pub(crate) async fn create(
        &self,
        journal: Arc<dyn SessionEventJournal>,
        event: DurableEvent,
    ) -> Result<StoredEventReceipt, SessionEventPublishError> {
        self.lane(&event.session_id, journal)?.create(event).await
    }

    pub(crate) async fn append(
        &self,
        journal: Arc<dyn SessionEventJournal>,
        event: DurableEvent,
    ) -> Result<StoredEventReceipt, SessionEventPublishError> {
        self.lane(&event.session_id, journal)?
            .commit(BatchableDurableCommit::Append, event)
            .await
    }

    pub(crate) async fn append_batch(
        &self,
        journal: Arc<dyn SessionEventJournal>,
        events: Vec<DurableEvent>,
    ) -> Result<Vec<StoredEventReceipt>, SessionEventPublishError> {
        let Some(first) = events.first() else {
            return Ok(Vec::new());
        };
        self.lane(&first.session_id, journal)?
            .commit_batch(BatchableDurableCommit::Append, events)
            .await
    }

    /// Append and fsync one event in the same ordered lane before publishing it.
    pub(crate) async fn append_and_sync(
        &self,
        journal: Arc<dyn SessionEventJournal>,
        event: DurableEvent,
    ) -> Result<StoredEventReceipt, SessionEventPublishError> {
        self.lane(&event.session_id, journal)?
            .commit(BatchableDurableCommit::AppendAndSync, event)
            .await
    }

    /// best-effort live 事件直发 observer,不进 lane。
    ///
    /// lane 在 durable commit 期间会 `await` 磁盘;live 事件入队会被写盘延迟
    /// 阻塞(尤其流式 delta)。直发打破「live 与 in-flight durable 严格同序」
    /// 的保证,保留的语义是:同一线程按序产生的事件按序到达(durable 发送方
    /// 在发后续 live 前都会 await durable 提交)。需要与 durable 严格同序的
    /// live 事件走 [`Self::publish_live_required`]。
    pub(crate) fn publish_live(&self, event: LiveEvent) -> Result<(), SessionEventPublishError> {
        {
            let state = self.state.lock();
            if state.closed || state.inactive_sessions.contains(&event.session_id) {
                return Err(SessionEventPublishError::Closed);
            }
        }
        let event = Event::from(event);
        perf_snapshot::capture_event("session.emit_live", &event);
        self.publication.publish(Arc::new(event));
        Ok(())
    }

    pub(crate) async fn publish_live_required(
        &self,
        journal: Arc<dyn SessionEventJournal>,
        event: LiveEvent,
    ) -> Result<(), SessionEventPublishError> {
        self.lane(&event.session_id, journal)?
            .publish_live_required(event)
            .await
    }

    pub async fn sync(
        &self,
        journal: Arc<dyn SessionEventJournal>,
        session_id: &SessionId,
    ) -> Result<(), SessionEventPublishError> {
        self.lane(session_id, journal)?.sync().await
    }

    pub async fn retry_uncertain_sync(
        &self,
        journal: Arc<dyn SessionEventJournal>,
        session_id: &SessionId,
        expected_through_seq: u64,
    ) -> Result<(), SessionEventPublishError> {
        self.lane(session_id, journal)?
            .retry_uncertain_sync(expected_through_seq)
            .await
    }

    pub async fn release(
        &self,
        journal: &dyn SessionEventJournal,
        session_id: &SessionId,
    ) -> Result<(), SessionEventPublishError> {
        let lane = {
            let mut state = self.state.lock();
            state.inactive_sessions.insert(session_id.clone());
            state.lanes.remove(session_id)
        };
        let result = match lane {
            Some(lane) => lane.shutdown().await,
            None => journal
                .sync_durable_events(session_id)
                .await
                .map_err(Into::into),
        };
        if result.is_err() {
            let mut state = self.state.lock();
            if !state.closed {
                state.inactive_sessions.remove(session_id);
            }
        }
        result
    }

    /// 在会话完成清理后移除 `inactive_sessions` 墓碑，防止已删或短期子会话导致内存无限增长。
    pub fn evict_inactive(&self, session_id: &SessionId) {
        self.state.lock().inactive_sessions.remove(session_id);
    }

    pub async fn shutdown(&self) {
        let lanes = {
            let mut state = self.state.lock();
            state.closed = true;
            state.inactive_sessions.clear();
            state
                .lanes
                .drain()
                .map(|(_, lane)| lane)
                .collect::<Vec<_>>()
        };
        for lane in lanes {
            if let Err(error) = lane.shutdown().await {
                tracing::warn!(%error, "failed to stop session event lane");
            }
        }
    }
}

enum PublishCommand {
    Create {
        event: DurableEvent,
        reply: oneshot::Sender<Result<StoredEventReceipt, SessionEventPublishError>>,
    },
    Durable {
        kind: BatchableDurableCommit,
        event: DurableEvent,
        reply: oneshot::Sender<Result<StoredEventReceipt, SessionEventPublishError>>,
    },
    DurableBatch {
        kind: BatchableDurableCommit,
        events: Vec<DurableEvent>,
        reply: oneshot::Sender<Result<Vec<StoredEventReceipt>, SessionEventPublishError>>,
    },
    Live(LiveEvent),
    Sync {
        reply: oneshot::Sender<Result<(), SessionEventPublishError>>,
    },
    RetryUncertainSync {
        expected_through_seq: u64,
        reply: oneshot::Sender<Result<(), SessionEventPublishError>>,
    },
    Shutdown {
        reply: oneshot::Sender<Result<(), SessionEventPublishError>>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchableDurableCommit {
    Append,
    AppendAndSync,
}

struct SessionEventLane {
    commands: mpsc::Sender<PublishCommand>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SessionEventLane {
    fn start(
        session_id: SessionId,
        journal: Arc<dyn SessionEventJournal>,
        observer: Arc<dyn SessionEventObserver>,
    ) -> Self {
        let (commands, receiver) = mpsc::channel(EVENT_PUBLISH_CAPACITY);
        let task = tokio::spawn(run_lane(session_id, journal, observer, receiver));
        Self {
            commands,
            task: Mutex::new(Some(task)),
        }
    }

    async fn request<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, SessionEventPublishError>>) -> PublishCommand,
    ) -> Result<T, SessionEventPublishError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.commands
            .send(build(reply_tx))
            .await
            .map_err(|_| SessionEventPublishError::Closed)?;
        reply_rx
            .await
            .map_err(|_| SessionEventPublishError::Closed)?
    }

    async fn create(
        &self,
        event: DurableEvent,
    ) -> Result<StoredEventReceipt, SessionEventPublishError> {
        self.request(|reply| PublishCommand::Create { event, reply })
            .await
    }

    async fn commit(
        &self,
        kind: BatchableDurableCommit,
        event: DurableEvent,
    ) -> Result<StoredEventReceipt, SessionEventPublishError> {
        self.request(|reply| PublishCommand::Durable { kind, event, reply })
            .await
    }

    async fn commit_batch(
        &self,
        kind: BatchableDurableCommit,
        events: Vec<DurableEvent>,
    ) -> Result<Vec<StoredEventReceipt>, SessionEventPublishError> {
        self.request(|reply| PublishCommand::DurableBatch {
            kind,
            events,
            reply,
        })
        .await
    }

    async fn publish_live_required(
        &self,
        event: LiveEvent,
    ) -> Result<(), SessionEventPublishError> {
        self.commands
            .send(PublishCommand::Live(event))
            .await
            .map_err(|_| SessionEventPublishError::Closed)
    }

    async fn sync(&self) -> Result<(), SessionEventPublishError> {
        self.request(|reply| PublishCommand::Sync { reply }).await
    }

    async fn retry_uncertain_sync(
        &self,
        expected_through_seq: u64,
    ) -> Result<(), SessionEventPublishError> {
        self.request(|reply| PublishCommand::RetryUncertainSync {
            expected_through_seq,
            reply,
        })
        .await
    }

    async fn shutdown(&self) -> Result<(), SessionEventPublishError> {
        let result = self
            .request(|reply| PublishCommand::Shutdown { reply })
            .await;
        let task = self.task.lock().take();
        if let Some(task) = task {
            task.await
                .map_err(|error| SessionEventPublishError::Task(error.to_string()))?;
        }
        result
    }
}

async fn run_lane(
    session_id: SessionId,
    journal: Arc<dyn SessionEventJournal>,
    observer: Arc<dyn SessionEventObserver>,
    mut commands: mpsc::Receiver<PublishCommand>,
) {
    tracing::debug!(%session_id, "session event lane started");
    let mut shutdown_reply = None;
    let mut pending = None;
    loop {
        let command = match pending.take() {
            Some(command) => command,
            None => match commands.recv().await {
                Some(command) => command,
                None => break,
            },
        };
        match command {
            PublishCommand::Create { event, reply } => {
                let result = journal
                    .create_session(event)
                    .await
                    .map_err(SessionEventPublishError::from)
                    .map(|stored| publish_durable(observer.as_ref(), "session.create", stored));
                let _ = reply.send(result);
            },
            PublishCommand::Durable { kind, event, reply } => {
                let mut events = vec![event];
                let mut replies = vec![reply];
                while events.len() < MAX_DURABLE_BATCH_SIZE {
                    match commands.try_recv() {
                        Ok(PublishCommand::Durable {
                            kind: next_kind,
                            event,
                            reply,
                        }) if next_kind == kind => {
                            events.push(event);
                            replies.push(reply);
                        },
                        Ok(command) => {
                            pending = Some(command);
                            break;
                        },
                        Err(_) => break,
                    }
                }

                match commit_durable_events(&journal, &session_id, kind, events).await {
                    Ok(stored_events) => {
                        for (stored, reply) in stored_events.into_iter().zip(replies) {
                            let receipt =
                                publish_durable(observer.as_ref(), "session.append_event", stored);
                            let _ = reply.send(Ok(receipt));
                        }
                    },
                    Err(error) => {
                        for reply in replies {
                            let _ = reply.send(Err(error.clone()));
                        }
                    },
                }
            },
            PublishCommand::DurableBatch {
                kind,
                events,
                reply,
            } => {
                let result = commit_durable_events(&journal, &session_id, kind, events)
                    .await
                    .map(|stored_events| {
                        stored_events
                            .into_iter()
                            .map(|stored| {
                                publish_durable(observer.as_ref(), "session.append_event", stored)
                            })
                            .collect()
                    });
                let _ = reply.send(result);
            },
            PublishCommand::Live(event) => {
                let event = Event::from(event);
                perf_snapshot::capture_event("session.emit_live", &event);
                observer.publish(Arc::new(event));
            },
            PublishCommand::Sync { reply } => {
                sync_lane(&journal, &session_id, reply).await;
            },
            PublishCommand::RetryUncertainSync {
                expected_through_seq,
                reply,
            } => {
                let result = retry_uncertain_sync(
                    journal.as_ref(),
                    observer.as_ref(),
                    &session_id,
                    expected_through_seq,
                )
                .await;
                let _ = reply.send(result);
            },
            PublishCommand::Shutdown { reply } => {
                commands.close();
                shutdown_reply = Some(reply);
            },
        }
    }
    if let Some(reply) = shutdown_reply {
        sync_lane(&journal, &session_id, reply).await;
    }
    tracing::debug!(%session_id, "session event lane stopped");
}

async fn commit_durable_events(
    journal: &Arc<dyn SessionEventJournal>,
    session_id: &SessionId,
    kind: BatchableDurableCommit,
    events: Vec<DurableEvent>,
) -> Result<Vec<StoredEvent>, SessionEventPublishError> {
    let batch_len = events.len();
    let commit_started = std::time::Instant::now();
    let result = match kind {
        BatchableDurableCommit::Append => journal.append_events(events).await,
        BatchableDurableCommit::AppendAndSync => journal.append_events_and_sync(events).await,
    };
    tracing::debug!(
        target: "astrcode::perf",
        %session_id,
        batch_len,
        elapsed_ms = commit_started.elapsed().as_secs_f64() * 1000.0,
        "durable commit blocks the session event lane"
    );
    let stored_events = result.map_err(SessionEventPublishError::from)?;
    if stored_events.len() == batch_len {
        Ok(stored_events)
    } else {
        Err(SessionEventPublishError::Task(format!(
            "event journal returned {} records for a batch of {}",
            stored_events.len(),
            batch_len
        )))
    }
}

async fn sync_lane(
    journal: &Arc<dyn SessionEventJournal>,
    session_id: &SessionId,
    reply: oneshot::Sender<Result<(), SessionEventPublishError>>,
) {
    let result = journal
        .sync_durable_events(session_id)
        .await
        .map_err(SessionEventPublishError::from);
    let _ = reply.send(result);
}

async fn retry_uncertain_sync(
    journal: &dyn SessionEventJournal,
    observer: &dyn SessionEventObserver,
    session_id: &SessionId,
    expected_through_seq: u64,
) -> Result<(), SessionEventPublishError> {
    let confirmed = journal
        .retry_uncertain_sync(session_id, expected_through_seq)
        .await
        .map_err(SessionEventPublishError::from)?;
    for stored in confirmed {
        let _ = publish_durable(observer, "session.append_event", stored);
    }
    Ok(())
}

fn publish_durable(
    observer: &dyn SessionEventObserver,
    capture_name: &'static str,
    stored: StoredEvent,
) -> StoredEventReceipt {
    let receipt = StoredEventReceipt {
        seq: stored.seq,
        id: stored.id.clone(),
    };
    let event = Event::from(stored);
    perf_snapshot::capture_event(capture_name, &event);
    observer.publish(Arc::new(event));
    receipt
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        sync::atomic::{AtomicBool, AtomicU64, Ordering},
        task::Poll,
    };

    use astrcode_core::{
        compaction::CompactStrategy,
        event::{
            CompactionDetails, DurableEventPayload, EventPayload, LiveEventPayload,
            PersistedSystemPrompt, SessionStarted, SystemPromptSource, TranscriptRewriteReason,
            transcript_prefix_fingerprint,
        },
        llm::{LlmMessage, TranscriptMessage},
        tool::SessionToolSelection,
        types::new_message_id,
    };
    use astrcode_storage::{
        SessionReader,
        testing::{fail_next_durable_sync, filesystem_session_repository},
    };
    use tempfile::tempdir;
    use tokio::sync::{Semaphore, mpsc};

    use super::*;
    use crate::test_support::ChannelObserver;

    struct ControlledJournal {
        next_seq: AtomicU64,
        gate_next: AtomicBool,
        fail_next: AtomicBool,
        fail_next_sync: AtomicBool,
        append_started: Semaphore,
        append_release: Semaphore,
        sync_count: AtomicU64,
        batch_sizes: Mutex<Vec<usize>>,
    }

    impl ControlledJournal {
        fn new() -> Self {
            Self {
                next_seq: AtomicU64::new(0),
                gate_next: AtomicBool::new(true),
                fail_next: AtomicBool::new(false),
                fail_next_sync: AtomicBool::new(false),
                append_started: Semaphore::new(0),
                append_release: Semaphore::new(0),
                sync_count: AtomicU64::new(0),
                batch_sizes: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl SessionEventJournal for ControlledJournal {
        async fn create_session(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
            self.append_event(event).await
        }

        async fn append_event(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
            if self.gate_next.swap(false, Ordering::AcqRel) {
                self.append_started.add_permits(1);
                self.append_release.acquire().await.unwrap().forget();
            }
            if self.fail_next.swap(false, Ordering::AcqRel) {
                return Err(StorageError::Unsupported("injected failure".into()));
            }
            let seq = self.next_seq.fetch_add(1, Ordering::AcqRel);
            Ok(StoredEvent::new(seq, event))
        }

        async fn append_events(
            &self,
            events: Vec<DurableEvent>,
        ) -> Result<Vec<StoredEvent>, StorageError> {
            self.batch_sizes.lock().push(events.len());
            let mut stored = Vec::with_capacity(events.len());
            for event in events {
                stored.push(self.append_event(event).await?);
            }
            Ok(stored)
        }

        async fn append_events_and_sync(
            &self,
            events: Vec<DurableEvent>,
        ) -> Result<Vec<StoredEvent>, StorageError> {
            let session_id = events
                .first()
                .map(|event| event.session_id.clone())
                .ok_or_else(|| StorageError::InvalidEvent("event batch cannot be empty".into()))?;
            let stored = self.append_events(events).await?;
            self.sync_durable_events(&session_id).await?;
            Ok(stored)
        }

        async fn sync_durable_events(&self, _session_id: &SessionId) -> Result<(), StorageError> {
            self.sync_count.fetch_add(1, Ordering::AcqRel);
            if self.fail_next_sync.swap(false, Ordering::AcqRel) {
                return Err(StorageError::Unsupported("injected sync failure".into()));
            }
            Ok(())
        }

        async fn retry_uncertain_sync(
            &self,
            _session_id: &SessionId,
            _expected_through_seq: u64,
        ) -> Result<Vec<StoredEvent>, StorageError> {
            Ok(Vec::new())
        }

        async fn ensure_no_uncertain_durability(
            &self,
            _session_id: &SessionId,
        ) -> Result<(), StorageError> {
            Ok(())
        }
    }

    async fn assert_pending<F: Future>(future: std::pin::Pin<&mut F>) {
        let mut future = future;
        std::future::poll_fn(|context| match future.as_mut().poll(context) {
            Poll::Pending => Poll::Ready(()),
            Poll::Ready(_) => panic!("event command completed before the commit gate opened"),
        })
        .await;
    }

    #[tokio::test]
    async fn synced_append_is_published_only_after_exact_uncertain_retry() {
        let dir = tempdir().unwrap();
        let session_id = SessionId::new("sink-uncertain-compact");
        let journal = Arc::new(filesystem_session_repository(dir.path().join("projects")));
        let journal_port: Arc<dyn SessionEventJournal> = journal.clone();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let sink = SessionEventSink::new(ChannelObserver::new(events_tx));

        sink.create(
            Arc::clone(&journal_port),
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::SessionStarted(SessionStarted {
                    working_dir: "/workspace".into(),
                    model_id: "model-a".into(),
                    model_override: None,
                    parent: None,
                    tool_selection: SessionToolSelection::default(),
                    source_extension: None,
                    initial_system_prompt: PersistedSystemPrompt {
                        text: "system".into(),
                        fingerprint: "fingerprint".into(),
                        extra_system_prompt: None,
                        source: SystemPromptSource::Native,
                    },
                }),
            ),
        )
        .await
        .unwrap();
        sink.append(
            Arc::clone(&journal_port),
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: "original".into(),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            ),
        )
        .await
        .unwrap();
        sink.sync(Arc::clone(&journal_port), &session_id)
            .await
            .unwrap();
        assert_eq!(events_rx.recv().await.unwrap().seq, Some(0));
        assert_eq!(events_rx.recv().await.unwrap().seq, Some(1));

        let before = journal.session_read_model(&session_id).await.unwrap();
        let provider_messages = before
            .model_context
            .messages
            .iter()
            .map(|message| Arc::clone(&message.message))
            .collect::<Vec<_>>();
        fail_next_durable_sync(&journal, &session_id).await.unwrap();
        let error = sink
            .append_and_sync(
                Arc::clone(&journal_port),
                DurableEvent::session(
                    session_id.clone(),
                    DurableEventPayload::TranscriptRewritten {
                        source_seq: before.stats.last_seq,
                        source_fingerprint: transcript_prefix_fingerprint(
                            &before.system_prompt.text,
                            &provider_messages,
                        )
                        .unwrap(),
                        messages: vec![TranscriptMessage::plain(LlmMessage::user("summary"))],
                        reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                            trigger: "manual".into(),
                            pre_tokens: 10,
                            post_tokens: 2,
                            summary: "summary".into(),
                            transcript_path: None,
                            strategy: CompactStrategy::Manual {
                                keep_recent_turns: None,
                            },
                        }),
                    },
                ),
            )
            .await
            .unwrap_err();
        let pending_seq = error.uncertain_through_seq().unwrap();
        assert_eq!(pending_seq, 2);
        assert!(events_rx.try_recv().is_err());
        assert_eq!(
            journal
                .session_read_model(&session_id)
                .await
                .unwrap()
                .stats
                .last_seq,
            1
        );
        assert!(
            sink.sync(Arc::clone(&journal_port), &session_id)
                .await
                .is_err()
        );
        assert!(sink.release(journal.as_ref(), &session_id).await.is_err());
        assert!(events_rx.try_recv().is_err());
        assert!(
            sink.retry_uncertain_sync(Arc::clone(&journal_port), &session_id, pending_seq + 1)
                .await
                .is_err()
        );

        sink.retry_uncertain_sync(Arc::clone(&journal_port), &session_id, pending_seq)
            .await
            .unwrap();
        let published = events_rx.recv().await.unwrap();
        assert_eq!(published.seq, Some(pending_seq));
        assert!(matches!(
            published.payload,
            EventPayload::Durable(DurableEventPayload::TranscriptRewritten { .. })
        ));
        sink.retry_uncertain_sync(journal_port, &session_id, pending_seq)
            .await
            .unwrap();
        assert!(events_rx.try_recv().is_err());
        assert_eq!(
            journal
                .session_read_model(&session_id)
                .await
                .unwrap()
                .stats
                .last_seq,
            pending_seq
        );
    }

    #[tokio::test]
    async fn sink_orders_events_hides_failed_commits_and_closes_cleanly() {
        let session_id = SessionId::new("ordered-session");
        let journal = Arc::new(ControlledJournal::new());
        let journal_port: Arc<dyn SessionEventJournal> = journal.clone();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let sink = Arc::new(SessionEventSink::new(ChannelObserver::new(events_tx)));

        let first_sink = Arc::clone(&sink);
        let first_journal = Arc::clone(&journal_port);
        let first_session_id = session_id.clone();
        let first = tokio::spawn(async move {
            first_sink
                .append(
                    first_journal,
                    DurableEvent::session(first_session_id, DurableEventPayload::TurnStarted),
                )
                .await
        });
        journal.append_started.acquire().await.unwrap().forget();

        sink.publish_live(LiveEvent::session(
            session_id.clone(),
            LiveEventPayload::AgentRunStarted,
        ))
        .unwrap();
        let mut second = Box::pin(sink.append(
            Arc::clone(&journal_port),
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::TurnEnded {
                    reason: astrcode_core::event::TurnEndReason::Completed {
                        finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                    },
                },
            ),
        ));
        assert_pending(second.as_mut()).await;

        journal.append_release.add_permits(1);
        assert_eq!(first.await.unwrap().unwrap().seq, 0);
        assert_eq!(second.await.unwrap().seq, 1);
        let events = [
            events_rx.recv().await.unwrap(),
            events_rx.recv().await.unwrap(),
            events_rx.recv().await.unwrap(),
        ];
        // best-effort live 直发,不再排在 in-flight durable 之后。
        assert!(matches!(events[0].payload, EventPayload::Live(_)));
        assert_eq!(events[1].seq, Some(0));
        assert_eq!(events[2].seq, Some(1));

        journal.fail_next.store(true, Ordering::Release);
        assert!(matches!(
            sink.append(
                Arc::clone(&journal_port),
                DurableEvent::session(session_id.clone(), DurableEventPayload::TurnStarted,),
            )
            .await,
            Err(SessionEventPublishError::Storage(_))
        ));
        assert!(events_rx.try_recv().is_err());

        journal.fail_next_sync.store(true, Ordering::Release);
        assert!(sink.release(journal.as_ref(), &session_id).await.is_err());
        sink.publish_live(LiveEvent::session(
            session_id.clone(),
            LiveEventPayload::AgentRunStarted,
        ))
        .unwrap();
        assert!(matches!(
            events_rx.recv().await.unwrap().payload,
            EventPayload::Live(_)
        ));

        sink.release(journal.as_ref(), &session_id).await.unwrap();
        assert_eq!(journal.sync_count.load(Ordering::Acquire), 2);
        assert!(matches!(
            sink.publish_live(LiveEvent::session(
                session_id.clone(),
                LiveEventPayload::AgentRunStarted,
            )),
            Err(SessionEventPublishError::Closed)
        ));

        sink.activate(&session_id).unwrap();
        sink.publish_live(LiveEvent::session(
            session_id.clone(),
            LiveEventPayload::AgentRunStarted,
        ))
        .unwrap();
        assert!(matches!(
            events_rx.recv().await.unwrap().payload,
            EventPayload::Live(_)
        ));
        sink.shutdown().await;
        // publish_live 不再创建 lane:最后一个 release 已摘除 lane 并完成 sync,
        // shutdown 时没有 lane 可停,sync 计数保持不变。
        assert_eq!(journal.sync_count.load(Ordering::Acquire), 2);
        assert!(matches!(
            sink.activate(&session_id),
            Err(SessionEventPublishError::Closed)
        ));
    }

    #[tokio::test]
    async fn lane_batches_only_consecutive_durable_appends() {
        let session_id = SessionId::new("batch-session");
        let journal = Arc::new(ControlledJournal::new());
        journal.gate_next.store(false, Ordering::Release);
        let journal_port: Arc<dyn SessionEventJournal> = journal.clone();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let observer = ChannelObserver::new(events_tx);
        let (commands, receiver) = mpsc::channel(8);

        let mut durable_replies = Vec::new();
        for payload in [
            DurableEventPayload::TurnStarted,
            DurableEventPayload::TurnEnded {
                reason: astrcode_core::event::TurnEndReason::Completed {
                    finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                },
            },
        ] {
            let (reply, received) = oneshot::channel();
            commands
                .send(PublishCommand::Durable {
                    kind: BatchableDurableCommit::Append,
                    event: DurableEvent::session(session_id.clone(), payload),
                    reply,
                })
                .await
                .unwrap();
            durable_replies.push(received);
        }
        commands
            .send(PublishCommand::Live(LiveEvent::session(
                session_id.clone(),
                LiveEventPayload::AgentRunStarted,
            )))
            .await
            .unwrap();
        let (third_reply, third_received) = oneshot::channel();
        commands
            .send(PublishCommand::Durable {
                kind: BatchableDurableCommit::Append,
                event: DurableEvent::session(session_id.clone(), DurableEventPayload::TurnStarted),
                reply: third_reply,
            })
            .await
            .unwrap();
        durable_replies.push(third_received);
        let (shutdown_reply, shutdown_received) = oneshot::channel();
        commands
            .send(PublishCommand::Shutdown {
                reply: shutdown_reply,
            })
            .await
            .unwrap();

        run_lane(session_id, journal_port, observer, receiver).await;
        for reply in durable_replies {
            reply.await.unwrap().unwrap();
        }
        shutdown_received.await.unwrap().unwrap();
        assert_eq!(&*journal.batch_sizes.lock(), &[2, 1]);
        let published = [
            events_rx.recv().await.unwrap(),
            events_rx.recv().await.unwrap(),
            events_rx.recv().await.unwrap(),
            events_rx.recv().await.unwrap(),
        ];
        assert_eq!(published[0].seq, Some(0));
        assert_eq!(published[1].seq, Some(1));
        assert!(matches!(published[2].payload, EventPayload::Live(_)));
        assert_eq!(published[3].seq, Some(2));
    }

    #[tokio::test]
    async fn deferred_publication_commits_in_order_and_discards_failed_creation_events() {
        let session_id = SessionId::new("deferred-session");
        let journal = Arc::new(ControlledJournal::new());
        journal.append_release.add_permits(1);
        let journal_port: Arc<dyn SessionEventJournal> = journal.clone();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let sink = SessionEventSink::new(ChannelObserver::new(events_tx));

        let publication = sink.defer_publication(session_id.clone()).unwrap();
        assert!(matches!(
            sink.defer_publication(session_id.clone()),
            Err(SessionEventPublishError::AlreadyDeferred { .. })
        ));
        sink.append(
            Arc::clone(&journal_port),
            DurableEvent::session(session_id.clone(), DurableEventPayload::TurnStarted),
        )
        .await
        .unwrap();
        sink.publish_live(LiveEvent::session(
            session_id.clone(),
            LiveEventPayload::AgentRunStarted,
        ))
        .unwrap();
        sink.sync(Arc::clone(&journal_port), &session_id)
            .await
            .unwrap();
        assert!(events_rx.try_recv().is_err());

        publication.commit();
        assert_eq!(events_rx.recv().await.unwrap().seq, Some(0));
        assert!(matches!(
            events_rx.recv().await.unwrap().payload,
            EventPayload::Live(_)
        ));

        let discarded = sink.defer_publication(session_id.clone()).unwrap();
        sink.append(
            Arc::clone(&journal_port),
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::TurnEnded {
                    reason: astrcode_core::event::TurnEndReason::Completed {
                        finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                    },
                },
            ),
        )
        .await
        .unwrap();
        sink.sync(journal_port, &session_id).await.unwrap();
        drop(discarded);
        assert!(events_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn best_effort_live_bypasses_the_lane_while_required_waits() {
        let session_id = SessionId::new("live-bypass-session");
        let journal = Arc::new(ControlledJournal::new());
        let journal_port: Arc<dyn SessionEventJournal> = journal.clone();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let sink = Arc::new(SessionEventSink::new(ChannelObserver::new(events_tx)));

        // lane 被一个 gated durable commit 占住。
        let commit_sink = Arc::clone(&sink);
        let commit_journal = Arc::clone(&journal_port);
        let commit_session_id = session_id.clone();
        let commit = tokio::spawn(async move {
            commit_sink
                .append(
                    commit_journal,
                    DurableEvent::session(commit_session_id, DurableEventPayload::TurnStarted),
                )
                .await
        });
        journal.append_started.acquire().await.unwrap().forget();

        // best-effort live 直发 observer,不被 in-flight durable 的写盘阻塞。
        sink.publish_live(LiveEvent::session(
            session_id.clone(),
            LiveEventPayload::AgentRunStarted,
        ))
        .unwrap();
        assert!(matches!(
            events_rx.recv().await.unwrap().payload,
            EventPayload::Live(LiveEventPayload::AgentRunStarted)
        ));
        assert!(events_rx.try_recv().is_err());

        // required live 仍走 lane:提交在 in-flight durable 之后排队,
        // 在 durable commit 完成前不会被 observer 看到。
        let required_sink = Arc::clone(&sink);
        let required_journal = Arc::clone(&journal_port);
        let required_session_id = session_id.clone();
        let required = tokio::spawn(async move {
            required_sink
                .publish_live_required(
                    required_journal,
                    LiveEvent::session(required_session_id, LiveEventPayload::CompactionStarted),
                )
                .await
        });
        required.await.unwrap().unwrap();
        // durable commit 未放行,lane 停在写盘上:required live 已入队但不可见。
        assert!(events_rx.try_recv().is_err());

        journal.append_release.add_permits(1);
        commit.await.unwrap().unwrap();
        sink.shutdown().await;

        assert_eq!(events_rx.recv().await.unwrap().seq, Some(0));
        assert!(matches!(
            events_rx.recv().await.unwrap().payload,
            EventPayload::Live(LiveEventPayload::CompactionStarted)
        ));
    }

    #[tokio::test]
    async fn evict_inactive_clears_released_session_tombstone() {
        let session_id = SessionId::new("ephemeral-child");
        let journal = Arc::new(ControlledJournal::new());
        journal.gate_next.store(false, Ordering::Release);
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let sink = SessionEventSink::new(ChannelObserver::new(events_tx));

        sink.release(journal.as_ref(), &session_id).await.unwrap();
        assert!(sink.state.lock().inactive_sessions.contains(&session_id));

        sink.evict_inactive(&session_id);
        assert!(!sink.state.lock().inactive_sessions.contains(&session_id));
    }

    #[tokio::test]
    async fn append_batch_commits_explicit_batch_in_one_journal_call() {
        let session_id = SessionId::new("batch-commit");
        let journal = Arc::new(ControlledJournal::new());
        journal.gate_next.store(false, Ordering::Release);
        let journal_port: Arc<dyn SessionEventJournal> = journal.clone();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let sink = SessionEventSink::new(ChannelObserver::new(events_tx));

        let receipts = sink
            .append_batch(
                journal_port,
                vec![
                    DurableEvent::session(session_id.clone(), DurableEventPayload::TurnStarted),
                    DurableEvent::session(
                        session_id.clone(),
                        DurableEventPayload::ErrorOccurred {
                            code: 1,
                            message: "one".into(),
                            recoverable: true,
                        },
                    ),
                    DurableEvent::session(
                        session_id.clone(),
                        DurableEventPayload::ErrorOccurred {
                            code: 2,
                            message: "two".into(),
                            recoverable: true,
                        },
                    ),
                ],
            )
            .await
            .unwrap();

        assert_eq!(receipts.len(), 3);
        assert_eq!(receipts[0].seq, 0);
        assert_eq!(receipts[1].seq, 1);
        assert_eq!(receipts[2].seq, 2);
        assert_eq!(*journal.batch_sizes.lock(), vec![3]);
        for expected_seq in 0..3 {
            assert_eq!(events_rx.recv().await.unwrap().seq, Some(expected_seq));
        }
        sink.shutdown().await;
    }
}
