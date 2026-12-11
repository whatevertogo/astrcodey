//! Session-scoped custom-event delivery, replay, retry, and quiescence.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use astrcode_core::{
    event::{CustomEventData, DurableEventPayload, Event, EventSender},
    types::SessionId,
};
use astrcode_extension_sdk::extension::{
    CustomEventContext, CustomEventDisposition, CustomEventHandler, CustomEventSubscription,
    internal::{custom_event_context, custom_event_subscription_matches},
};
use astrcode_storage::{EventConsumerCheckpointOutcome, EventConsumerFailureOutcome, SessionStore};
use tokio::sync::{Notify, OwnedSemaphorePermit};

use super::{ExtensionRunner, ExtensionView, host_invoker::ExtensionCallContextInput};

const CUSTOM_EVENT_CONCURRENCY: usize = 64;
pub(super) const MAX_CUSTOM_EVENT_CASCADE_DEPTH: u8 = 8;
const CUSTOM_EVENT_RETRY_INITIAL_DELAY: Duration = Duration::from_millis(250);
const CUSTOM_EVENT_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);
const CUSTOM_EVENT_QUARANTINE_AFTER: u32 = 20;

type CustomEventLanes = parking_lot::Mutex<HashMap<CustomEventLaneId, Weak<CustomEventLane>>>;
type CustomEventQuiescing = parking_lot::Mutex<HashSet<SessionId>>;

type CustomEventSenderFactory =
    Arc<dyn Fn(Option<astrcode_core::types::TurnId>) -> EventSender + Send + Sync>;

pub(super) fn custom_event_consumer_id(
    extension_id: &str,
    subscription: &CustomEventSubscription,
) -> String {
    format!(
        "{extension_id}:{}:v{}",
        subscription.id, subscription.consumer_version
    )
}

/// True when the event is within the cascade budget and matches the subscription.
pub(super) fn custom_event_matches_subscription(
    subscription: &CustomEventSubscription,
    event: &CustomEventData,
) -> bool {
    event.cascade_depth <= MAX_CUSTOM_EVENT_CASCADE_DEPTH
        && custom_event_subscription_matches(subscription, &event.extension_id, &event.event_type)
}

#[derive(Clone)]
#[doc(hidden)]
pub struct CustomEventSession {
    pub(super) event_store: Arc<dyn SessionStore>,
    event_sender: CustomEventSenderFactory,
}

impl CustomEventSession {
    pub fn new(
        event_store: Arc<dyn SessionStore>,
        event_sender: impl Fn(Option<astrcode_core::types::TurnId>) -> EventSender
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            event_store,
            event_sender: Arc::new(event_sender),
        }
    }

    fn event_sender(&self, turn_id: Option<astrcode_core::types::TurnId>) -> EventSender {
        (self.event_sender)(turn_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct CustomEventLaneId {
    generation: u64,
    session_id: astrcode_core::types::SessionId,
    consumer_id: String,
}

enum DurableReconcileTarget {
    Through(u64),
    Full,
}

impl DurableReconcileTarget {
    fn from_through_seq(through_seq: Option<u64>) -> Self {
        match through_seq {
            Some(seq) => Self::Through(seq),
            None => Self::Full,
        }
    }

    fn merge(&mut self, other: Self) {
        match (&*self, other) {
            (Self::Full, _) | (_, Self::Full) => *self = Self::Full,
            (Self::Through(current), Self::Through(next)) => {
                *self = Self::Through((*current).max(next));
            },
        }
    }

    fn into_through_seq(self) -> Option<u64> {
        match self {
            Self::Through(seq) => Some(seq),
            Self::Full => None,
        }
    }
}

struct LaneQueue {
    items: VecDeque<CustomEventLaneCommand>,
    closed: bool,
}

struct LaneQueueState {
    queue: parking_lot::Mutex<LaneQueue>,
    notify: Notify,
}

pub(super) struct CustomEventLane {
    state: Arc<LaneQueueState>,
    consumer: Arc<CustomEventConsumer>,
    stopped: tokio_util::sync::CancellationToken,
}

impl CustomEventLane {
    fn is_closed(&self) -> bool {
        self.stopped.is_cancelled() || self.state.queue.lock().closed
    }
}

impl Drop for CustomEventLane {
    fn drop(&mut self) {
        self.state.queue.lock().closed = true;
        self.state.notify.notify_one();
    }
}

struct CustomEventLaneStopGuard {
    state: Arc<LaneQueueState>,
    stopped: tokio_util::sync::CancellationToken,
}

impl Drop for CustomEventLaneStopGuard {
    fn drop(&mut self) {
        self.state.queue.lock().closed = true;
        self.stopped.cancel();
    }
}

enum CustomEventLaneCommand {
    Live {
        _lane: Arc<CustomEventLane>,
        _permit: OwnedSemaphorePermit,
        event: Arc<Event>,
        session: CustomEventSession,
    },
    ReconcileDurable {
        lane: Arc<CustomEventLane>,
        session: CustomEventSession,
        target: DurableReconcileTarget,
    },
}

struct CustomEventConsumer {
    view: Arc<ExtensionView>,
    permits: Arc<tokio::sync::Semaphore>,
    extension_id: String,
    consumer_id: String,
    subscription: CustomEventSubscription,
    cancellation: tokio_util::sync::CancellationToken,
    handler: Arc<dyn CustomEventHandler>,
    metrics: Arc<CustomEventConsumerMetrics>,
    session_id: astrcode_core::types::SessionId,
}

struct CustomEventInvocation {
    _lane: Arc<CustomEventLane>,
    consumer: Arc<CustomEventConsumer>,
    cancellation: tokio_util::sync::CancellationToken,
    context: CustomEventContext,
    event_store: Arc<dyn SessionStore>,
    seq: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CustomEventInvocationOutcome {
    Consumed,
    Paused,
    Retry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DurableItemOutcome {
    Consumed,
    Paused,
    Aborted,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CustomEventConsumerKey {
    session_id: SessionId,
    consumer_id: String,
}

impl CustomEventConsumerKey {
    fn new(session_id: &SessionId, consumer_id: &str) -> Self {
        Self {
            session_id: session_id.clone(),
            consumer_id: consumer_id.to_owned(),
        }
    }
}

type CustomEventConsumerMetricsMap =
    parking_lot::Mutex<HashMap<CustomEventConsumerKey, Arc<CustomEventConsumerMetrics>>>;

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CustomEventConsumerMetricsSnapshot {
    pub(super) in_flight: bool,
    pub(super) failed_attempts: u64,
    pub(super) consecutive_failures: u64,
}

#[derive(Default)]
pub(super) struct CustomEventConsumerMetrics {
    active_deliveries: AtomicU64,
    failed_attempts: AtomicU64,
    consecutive_failures: AtomicU64,
    became_idle: Notify,
}

impl CustomEventConsumerMetrics {
    fn track_delivery(&self) -> ActiveDelivery<'_> {
        self.active_deliveries.fetch_add(1, Ordering::AcqRel);
        ActiveDelivery(self)
    }

    fn record_failure(&self) {
        self.failed_attempts.fetch_add(1, Ordering::Relaxed);
        self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
    }

    fn record_success(&self) {
        self.consecutive_failures.store(0, Ordering::Relaxed);
    }

    pub(super) fn snapshot(&self) -> CustomEventConsumerMetricsSnapshot {
        CustomEventConsumerMetricsSnapshot {
            in_flight: self.active_deliveries.load(Ordering::Acquire) != 0,
            failed_attempts: self.failed_attempts.load(Ordering::Relaxed),
            consecutive_failures: self.consecutive_failures.load(Ordering::Relaxed),
        }
    }

    pub(super) async fn wait_until_idle(&self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, async {
            loop {
                let became_idle = self.became_idle.notified();
                if self.active_deliveries.load(Ordering::Acquire) == 0 {
                    return;
                }
                became_idle.await;
            }
        })
        .await
        .is_ok()
    }
}

struct ActiveDelivery<'a>(&'a CustomEventConsumerMetrics);

impl Drop for ActiveDelivery<'_> {
    fn drop(&mut self) {
        if self.0.active_deliveries.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.became_idle.notify_waiters();
        }
    }
}

async fn run_custom_event_lane(
    consumer: Arc<CustomEventConsumer>,
    state: Arc<LaneQueueState>,
    _stopped: CustomEventLaneStopGuard,
) {
    loop {
        let command = loop {
            if consumer.cancellation.is_cancelled() {
                return;
            }
            let notified = state.notify.notified();
            let next = {
                let mut queue = state.queue.lock();
                if let Some(command) = queue.items.pop_front() {
                    Some(command)
                } else if queue.closed {
                    return;
                } else {
                    None
                }
            };
            if let Some(command) = next {
                break command;
            }
            tokio::select! {
                biased;
                () = consumer.cancellation.cancelled() => return,
                () = notified => {},
            }
        };
        match command {
            CustomEventLaneCommand::Live {
                _lane,
                _permit,
                event,
                session,
            } => {
                if let Some(invocation) = consumer.invocation(_lane, &event, &session).await {
                    let _ = run_custom_event_invocation(invocation).await;
                }
                drop(_permit);
            },
            CustomEventLaneCommand::ReconcileDurable {
                lane,
                session,
                target,
            } => {
                reconcile_durable_custom_events(
                    &consumer,
                    &lane,
                    &session,
                    target.into_through_seq(),
                )
                .await;
            },
        }
    }
}

async fn retry_with_backoff<T, F, Fut>(
    cancellation: &tokio_util::sync::CancellationToken,
    mut attempt: F,
) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let mut retry_delay = CUSTOM_EVENT_RETRY_INITIAL_DELAY;
    loop {
        if cancellation.is_cancelled() {
            return None;
        }
        if let Some(outcome) = attempt().await {
            return Some(outcome);
        }
        tokio::select! {
            biased;
            () = cancellation.cancelled() => return None,
            () = tokio::time::sleep(retry_delay) => {},
        }
        retry_delay = retry_delay
            .saturating_mul(2)
            .min(CUSTOM_EVENT_RETRY_MAX_DELAY);
    }
}

async fn reconcile_durable_custom_events(
    consumer: &Arc<CustomEventConsumer>,
    lane: &Arc<CustomEventLane>,
    session: &CustomEventSession,
    through_seq: Option<u64>,
) {
    retry_with_backoff(&consumer.cancellation, || async {
        reconcile_durable_custom_events_once(consumer, lane, session, through_seq)
            .await
            .then_some(())
    })
    .await;
}

async fn reconcile_durable_custom_events_once(
    consumer: &Arc<CustomEventConsumer>,
    lane: &Arc<CustomEventLane>,
    session: &CustomEventSession,
    through_seq: Option<u64>,
) -> bool {
    let state = match session
        .event_store
        .event_consumer_state(&consumer.session_id, &consumer.consumer_id)
        .await
    {
        Ok(state) => state,
        Err(error) => {
            consumer.metrics.record_failure();
            tracing::warn!(
                extension_id = consumer.extension_id,
                session_id = %consumer.session_id,
                %error,
                "failed to read custom event consumer checkpoint"
            );
            return false;
        },
    };
    if state.paused {
        return true;
    }
    let stored_events = match state.checkpoint {
        Some(seq) => {
            let cursor = seq.to_string();
            session
                .event_store
                .replay_from(&consumer.session_id, &cursor)
                .await
        },
        None => {
            session
                .event_store
                .replay_events(&consumer.session_id)
                .await
        },
    };
    let stored_events = match stored_events {
        Ok(events) => events
            .into_iter()
            .take_while(|event| through_seq.is_none_or(|through_seq| event.seq <= through_seq))
            .collect::<Vec<_>>(),
        Err(error) => {
            consumer.metrics.record_failure();
            tracing::warn!(
                extension_id = consumer.extension_id,
                session_id = %consumer.session_id,
                %error,
                "failed to replay durable custom events"
            );
            return false;
        },
    };

    let replay_head = stored_events.last().map(|event| event.seq);
    for stored in stored_events {
        let custom_event = match &stored.payload {
            DurableEventPayload::CustomEvent(custom_event) => custom_event,
            _ => continue,
        };
        if !custom_event_matches_subscription(&consumer.subscription, custom_event) {
            if custom_event.cascade_depth > MAX_CUSTOM_EVENT_CASCADE_DEPTH
                && custom_event_subscription_matches(
                    &consumer.subscription,
                    &custom_event.extension_id,
                    &custom_event.event_type,
                )
            {
                tracing::warn!(
                    event_id = %stored.id,
                    cascade_depth = custom_event.cascade_depth,
                    "custom event cascade depth exceeded"
                );
            }
            continue;
        }

        let event = Arc::new(Event::from(stored));
        let item_outcome = retry_with_backoff(&consumer.cancellation, || async {
            let permit = tokio::select! {
                biased;
                () = consumer.cancellation.cancelled() => return Some(DurableItemOutcome::Aborted),
                result = Arc::clone(&consumer.permits).acquire_owned() => match result {
                    Ok(permit) => permit,
                    Err(_) => return Some(DurableItemOutcome::Aborted),
                },
            };
            // Each retry builds a fresh invocation and cancellation token because
            // `run_recorded_hook` cancels the per-attempt token when an attempt ends.
            let Some(invocation) = consumer.invocation(Arc::clone(lane), &event, session).await
            else {
                return Some(DurableItemOutcome::Aborted);
            };
            let outcome = run_custom_event_invocation(invocation).await;
            drop(permit);
            match outcome {
                CustomEventInvocationOutcome::Consumed => Some(DurableItemOutcome::Consumed),
                CustomEventInvocationOutcome::Paused => Some(DurableItemOutcome::Paused),
                CustomEventInvocationOutcome::Retry => None,
            }
        })
        .await;
        match item_outcome {
            Some(DurableItemOutcome::Consumed) => {},
            Some(DurableItemOutcome::Paused) => return true,
            Some(DurableItemOutcome::Aborted) | None => return false,
        }
    }
    if let Some(replay_head) = replay_head {
        match session
            .event_store
            .checkpoint_event_consumer(
                &consumer.session_id,
                &consumer.consumer_id,
                state.revision,
                replay_head,
            )
            .await
        {
            Ok(EventConsumerCheckpointOutcome::Accepted) => {},
            Ok(EventConsumerCheckpointOutcome::StaleRevision) => return false,
            Err(error) => {
                consumer.metrics.record_failure();
                tracing::warn!(
                    extension_id = consumer.extension_id,
                    %error,
                    "failed to checkpoint inspected custom events"
                );
                return false;
            },
        }
    }
    consumer.metrics.record_success();
    true
}

impl CustomEventConsumer {
    async fn invocation(
        self: &Arc<Self>,
        lane: Arc<CustomEventLane>,
        event: &Arc<Event>,
        session: &CustomEventSession,
    ) -> Option<CustomEventInvocation> {
        let custom_event = event.payload.custom_event()?;
        let session_store_dir = match session
            .event_store
            .session_store_dir(&event.session_id)
            .await
        {
            Ok(session_store_dir) => session_store_dir,
            Err(error) => {
                tracing::warn!(
                    event_id = %event.id,
                    extension_id = self.extension_id,
                    %error,
                    "failed to resolve custom event session storage"
                );
                return None;
            },
        };
        let call = match self.view.make_registered_extension_call_context(
            &self.extension_id,
            ExtensionCallContextInput {
                session_id: Some(event.session_id.clone()),
                session_store_dir,
                event_tx: Some(session.event_sender(event.turn_id.clone())),
                event_causation: Some((event.id.clone(), custom_event.cascade_depth)),
                ..ExtensionCallContextInput::unscoped(self.cancellation.clone())
            },
        ) {
            Ok(call) => call,
            Err(error) => {
                tracing::warn!(
                    event_id = %event.id,
                    extension_id = self.extension_id,
                    %error,
                    "failed to build custom event context"
                );
                return None;
            },
        };
        let cancellation = call.cancellation().clone();
        let context = custom_event_context(
            call,
            event.session_id.clone(),
            event.turn_id.as_ref().map(ToString::to_string),
            event.id.clone(),
            event.seq,
            custom_event.extension_id.clone(),
            custom_event.event_type.clone(),
            custom_event.schema_version,
            custom_event.causation_id.clone(),
            custom_event.cascade_depth,
            custom_event.payload.clone(),
        );
        Some(CustomEventInvocation {
            _lane: lane,
            consumer: Arc::clone(self),
            cancellation,
            context,
            event_store: Arc::clone(&session.event_store),
            seq: event.seq,
        })
    }
}

#[tracing::instrument(
    name = "custom_event.delivery",
    skip(invocation),
    fields(
        extension_id = %invocation.consumer.extension_id,
        consumer_id = %invocation.consumer.consumer_id,
        session_id = %invocation.consumer.session_id,
        seq = ?invocation.seq,
    )
)]
async fn run_custom_event_invocation(
    invocation: CustomEventInvocation,
) -> CustomEventInvocationOutcome {
    let consumer = &invocation.consumer;
    let _active_delivery = consumer.metrics.track_delivery();
    let state = match invocation
        .event_store
        .event_consumer_state(&consumer.session_id, &consumer.consumer_id)
        .await
    {
        Ok(state) => state,
        Err(error) => {
            consumer.metrics.record_failure();
            tracing::warn!(
                extension_id = consumer.extension_id,
                %error,
                "failed to read custom event consumer state"
            );
            return CustomEventInvocationOutcome::Retry;
        },
    };
    if state.paused {
        return CustomEventInvocationOutcome::Paused;
    }
    if let Some(seq) = invocation.seq
        && state.checkpoint.is_some_and(|checkpoint| checkpoint >= seq)
    {
        return CustomEventInvocationOutcome::Consumed;
    }
    let result = consumer
        .view
        .run_recorded_hook(
            &consumer.extension_id,
            "custom_event",
            invocation.cancellation,
            consumer.handler.handle(invocation.context),
        )
        .await;
    let disposition = match result {
        Ok(disposition) => disposition,
        Err(error) => {
            tracing::warn!(
                extension_id = consumer.extension_id,
                %error,
                "custom event handler failed"
            );
            CustomEventDisposition::retry(error.to_string())
        },
    };
    let failure = match &disposition {
        CustomEventDisposition::Ack => None,
        CustomEventDisposition::Retry { reason } => Some((reason.as_str(), false)),
        CustomEventDisposition::DeadLetter { reason } => Some((reason.as_str(), true)),
    };
    if let Some((reason, explicit_dead_letter)) = failure {
        consumer.metrics.record_failure();
        let quarantine_after = if explicit_dead_letter {
            1
        } else {
            CUSTOM_EVENT_QUARANTINE_AFTER
        };
        if let Some(seq) = invocation.seq {
            match invocation
                .event_store
                .record_event_consumer_failure(
                    &consumer.session_id,
                    &consumer.consumer_id,
                    state.revision,
                    seq,
                    reason,
                    quarantine_after,
                )
                .await
            {
                Ok(EventConsumerFailureOutcome::Quarantined { attempts }) => {
                    consumer.metrics.record_success();
                    tracing::error!(
                        extension_id = consumer.extension_id,
                        session_id = %consumer.session_id,
                        seq,
                        attempts,
                        explicit_dead_letter,
                        "custom event moved to quarantine"
                    );
                    return CustomEventInvocationOutcome::Consumed;
                },
                Ok(EventConsumerFailureOutcome::AlreadyConsumed) => {
                    consumer.metrics.record_success();
                    return CustomEventInvocationOutcome::Consumed;
                },
                Ok(EventConsumerFailureOutcome::Recorded { .. }) => {},
                Ok(EventConsumerFailureOutcome::StaleRevision) => {
                    return CustomEventInvocationOutcome::Retry;
                },
                Err(storage_error) => {
                    tracing::warn!(
                        extension_id = consumer.extension_id,
                        session_id = %consumer.session_id,
                        seq,
                        %storage_error,
                        "failed to persist custom event delivery failure"
                    );
                    return CustomEventInvocationOutcome::Retry;
                },
            }
        }
        if explicit_dead_letter {
            consumer.metrics.record_success();
            return CustomEventInvocationOutcome::Consumed;
        }
        return CustomEventInvocationOutcome::Retry;
    }
    if let Some(seq) = invocation.seq {
        match invocation
            .event_store
            .checkpoint_event_consumer(
                &consumer.session_id,
                &consumer.consumer_id,
                state.revision,
                seq,
            )
            .await
        {
            Ok(EventConsumerCheckpointOutcome::Accepted) => {},
            Ok(EventConsumerCheckpointOutcome::StaleRevision) => {
                return CustomEventInvocationOutcome::Retry;
            },
            Err(error) => {
                consumer.metrics.record_failure();
                tracing::warn!(
                    extension_id = consumer.extension_id,
                    %error,
                    "failed to checkpoint custom event consumer"
                );
                return CustomEventInvocationOutcome::Retry;
            },
        }
    }
    consumer.metrics.record_success();
    CustomEventInvocationOutcome::Consumed
}

/// Owns session-scoped custom-event delivery permits, lanes, quiescence state, and consumer
/// metrics outside the generation-scoped [`ExtensionView`].
pub(super) struct CustomEventBroker {
    permits: Arc<tokio::sync::Semaphore>,
    lanes: CustomEventLanes,
    quiescing: CustomEventQuiescing,
    metrics: CustomEventConsumerMetricsMap,
}

impl Default for CustomEventBroker {
    fn default() -> Self {
        Self {
            permits: Arc::new(tokio::sync::Semaphore::new(CUSTOM_EVENT_CONCURRENCY)),
            lanes: CustomEventLanes::default(),
            quiescing: CustomEventQuiescing::default(),
            metrics: CustomEventConsumerMetricsMap::default(),
        }
    }
}

impl CustomEventBroker {
    pub(super) fn lane(
        &self,
        view: &Arc<ExtensionView>,
        extension_id: &str,
        subscription: &CustomEventSubscription,
        handler: &Arc<dyn CustomEventHandler>,
        session_id: &SessionId,
    ) -> Option<Arc<CustomEventLane>> {
        let consumer_id = custom_event_consumer_id(extension_id, subscription);
        let lane_id = CustomEventLaneId {
            generation: view.generation,
            session_id: session_id.clone(),
            consumer_id: consumer_id.clone(),
        };
        let mut lanes = self.lanes.lock();
        if self.quiescing.lock().contains(session_id) {
            return None;
        }
        lanes.retain(|_, lane| lane.strong_count() > 0);
        if let Some(lane) = lanes
            .get(&lane_id)
            .and_then(Weak::upgrade)
            .filter(|lane| !lane.is_closed())
        {
            return Some(lane);
        }

        let consumer = Arc::new(self.consumer(
            view,
            extension_id,
            consumer_id,
            subscription,
            handler,
            session_id,
        )?);
        let state = Arc::new(LaneQueueState {
            queue: parking_lot::Mutex::new(LaneQueue {
                items: VecDeque::new(),
                closed: false,
            }),
            notify: Notify::new(),
        });
        let stopped = tokio_util::sync::CancellationToken::new();
        let lane = Arc::new(CustomEventLane {
            state: Arc::clone(&state),
            consumer: Arc::clone(&consumer),
            stopped: stopped.clone(),
        });
        lanes.insert(lane_id, Arc::downgrade(&lane));
        view.spawn_extension_task(
            extension_id,
            "custom-event-lane",
            run_custom_event_lane(
                consumer,
                Arc::clone(&state),
                CustomEventLaneStopGuard { state, stopped },
            ),
        );
        Some(lane)
    }

    fn consumer(
        &self,
        view: &Arc<ExtensionView>,
        extension_id: &str,
        consumer_id: String,
        subscription: &CustomEventSubscription,
        handler: &Arc<dyn CustomEventHandler>,
        session_id: &SessionId,
    ) -> Option<CustomEventConsumer> {
        let Some(generation) = view.index.extensions.get(extension_id) else {
            tracing::warn!(extension_id, "custom event consumer has no task owner");
            return None;
        };
        let metrics = self.consumer_metrics(session_id, &consumer_id);
        Some(CustomEventConsumer {
            view: Arc::clone(view),
            permits: Arc::clone(&self.permits),
            extension_id: extension_id.to_owned(),
            consumer_id,
            subscription: subscription.clone(),
            cancellation: generation.tasks.cancellation().child_token(),
            handler: Arc::clone(handler),
            metrics,
            session_id: session_id.clone(),
        })
    }

    pub(super) fn try_acquire_live_permit(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.permits).try_acquire_owned().ok()
    }

    pub(super) fn signal_durable(
        lane: &Arc<CustomEventLane>,
        session: CustomEventSession,
        through_seq: Option<u64>,
    ) -> bool {
        let target = DurableReconcileTarget::from_through_seq(through_seq);
        let mut queue = lane.state.queue.lock();
        if queue.closed || lane.stopped.is_cancelled() {
            return false;
        }
        // Only coalesce consecutive durable reconciliations; never merge across an
        // intervening `Live` command so durable/live ordering barriers stay intact.
        if let Some(CustomEventLaneCommand::ReconcileDurable {
            session: existing_session,
            target: existing_target,
            ..
        }) = queue.items.back_mut()
        {
            *existing_session = session;
            existing_target.merge(target);
            return true;
        }
        queue
            .items
            .push_back(CustomEventLaneCommand::ReconcileDurable {
                lane: Arc::clone(lane),
                session,
                target,
            });
        drop(queue);
        lane.state.notify.notify_one();
        true
    }

    fn enqueue_live(
        lane: &Arc<CustomEventLane>,
        permit: OwnedSemaphorePermit,
        event: Arc<Event>,
        session: CustomEventSession,
    ) -> bool {
        let mut queue = lane.state.queue.lock();
        if queue.closed || lane.stopped.is_cancelled() {
            return false;
        }
        queue.items.push_back(CustomEventLaneCommand::Live {
            _lane: Arc::clone(lane),
            _permit: permit,
            event,
            session,
        });
        drop(queue);
        lane.state.notify.notify_one();
        true
    }

    pub(super) async fn quiesce_session(&self, session_id: &SessionId) {
        self.quiescing.lock().insert(session_id.clone());
        let lanes = self.take_session_lanes(session_id);
        for lane in &lanes {
            lane.consumer.cancellation.cancel();
        }
        for lane in lanes {
            lane.stopped.cancelled().await;
        }
    }

    pub(super) fn resume_session(&self, session_id: &SessionId) {
        self.quiescing.lock().remove(session_id);
    }

    pub(super) fn forget_session(&self, session_id: &SessionId) {
        for lane in self.take_session_lanes(session_id) {
            lane.consumer.cancellation.cancel();
        }
        self.quiescing.lock().remove(session_id);
        self.metrics
            .lock()
            .retain(|key, _| key.session_id != *session_id);
    }

    fn take_session_lanes(&self, session_id: &SessionId) -> Vec<Arc<CustomEventLane>> {
        let mut lanes = self.lanes.lock();
        let mut removed = Vec::new();
        lanes.retain(|lane_id, lane| {
            if lane_id.session_id == *session_id {
                if let Some(lane) = lane.upgrade() {
                    removed.push(lane);
                }
                false
            } else {
                lane.strong_count() > 0
            }
        });
        removed
    }

    pub(super) fn consumer_metrics(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
    ) -> Arc<CustomEventConsumerMetrics> {
        Arc::clone(
            self.metrics
                .lock()
                .entry(CustomEventConsumerKey::new(session_id, consumer_id))
                .or_default(),
        )
    }

    pub(super) fn consumer_metrics_snapshot(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
    ) -> CustomEventConsumerMetricsSnapshot {
        self.metrics
            .lock()
            .get(&CustomEventConsumerKey::new(session_id, consumer_id))
            .map(|metrics| metrics.snapshot())
            .unwrap_or_default()
    }
}

impl ExtensionRunner {
    pub fn observe_custom_event(&self, event: Arc<Event>, session: CustomEventSession) -> bool {
        let Some(custom_event) = event.payload.custom_event() else {
            return true;
        };
        let durable = event.payload.as_durable().is_some();
        if custom_event.cascade_depth > MAX_CUSTOM_EVENT_CASCADE_DEPTH {
            tracing::warn!(
                event_id = %event.id,
                cascade_depth = custom_event.cascade_depth,
                "custom event cascade depth exceeded"
            );
            return true;
        }

        let view = self.turn_extension_view();
        let mut fully_admitted = true;
        for (extension_id, subscription, handler) in &view.index.custom_event {
            if !custom_event_matches_subscription(subscription, custom_event) {
                continue;
            }
            let Some(lane) = self.custom_events.lane(
                &view,
                extension_id,
                subscription,
                handler,
                &event.session_id,
            ) else {
                fully_admitted = false;
                continue;
            };
            if durable {
                if !CustomEventBroker::signal_durable(&lane, session.clone(), event.seq) {
                    fully_admitted = false;
                }
                continue;
            }

            let Some(permit) = self.custom_events.try_acquire_live_permit() else {
                tracing::warn!(
                    event_id = %event.id,
                    extension_id,
                    "live custom event dispatch capacity exhausted"
                );
                fully_admitted = false;
                continue;
            };
            if !CustomEventBroker::enqueue_live(&lane, permit, Arc::clone(&event), session.clone())
            {
                tracing::warn!(
                    event_id = %event.id,
                    extension_id,
                    "custom event lane stopped before admission"
                );
                fully_admitted = false;
            }
        }
        fully_admitted
    }

    /// Wakes every durable consumer for one session after startup or extension reload.
    #[doc(hidden)]
    pub fn reconcile_custom_events(
        &self,
        session_id: &astrcode_core::types::SessionId,
        session: CustomEventSession,
    ) -> bool {
        let view = self.turn_extension_view();
        let mut fully_admitted = true;
        for (extension_id, subscription, handler) in &view.index.custom_event {
            let Some(lane) =
                self.custom_events
                    .lane(&view, extension_id, subscription, handler, session_id)
            else {
                fully_admitted = false;
                continue;
            };
            if !CustomEventBroker::signal_durable(&lane, session.clone(), None) {
                fully_admitted = false;
            }
        }
        fully_admitted
    }

    /// Stops admission and waits until every delivery lane for one session has exited.
    ///
    /// The caller must either [`Self::forget_custom_event_session`] after removing the
    /// session, or [`Self::resume_custom_event_session`] if the storage operation fails.
    pub async fn quiesce_custom_event_session(&self, session_id: &SessionId) {
        self.custom_events.quiesce_session(session_id).await;
    }

    /// Re-opens custom-event admission after a failed session storage transition.
    pub fn resume_custom_event_session(&self, session_id: &SessionId, session: CustomEventSession) {
        self.custom_events.resume_session(session_id);
        self.reconcile_custom_events(session_id, session);
    }

    pub fn forget_custom_event_session(&self, session_id: &SessionId) {
        self.custom_events.forget_session(session_id);
    }
}
