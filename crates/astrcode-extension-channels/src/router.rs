//! Unified inbound routing, authorization, built-in channel commands, and per-origin execution.

use std::{
    collections::HashMap,
    sync::{Arc, Weak},
    time::Duration,
};

use astrcode_extension_sdk::{
    extension::{ExtensionError, ExtensionTasks, ServiceKey},
    host::{ServiceClient, SessionControlClient},
    wire::session::{
        HostCreateRootSessionRequest, HostForkRootSessionRequest, HostRootSubmitTurnRequest,
        HostSessionStateOutput, HostSessionTargetRequest, HostSubmitTurnOutput,
        SessionLifecycleStateDto, SessionPhaseDto,
    },
};
use parking_lot::Mutex as ParkingMutex;
use tokio::sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::{
    EXTENSION_ID,
    chunking::split_reply,
    config::{QqChannelConfig, QqOfficialChannelConfig, TelegramChannelConfig},
    message_store::{ChannelMessageStore, MessageDirection, NewChannelMessageBinding},
    origin::{ChatKind, InboundEnvelope, ReplyTarget},
    session_store::{ChannelSessionBinding, SessionStore},
    status::{ChannelStatusTracker, sleep_or_cancel},
};

const MAX_GLOBAL_INFLIGHT_TURNS: usize = 32;
const MAX_QUEUED_PER_ORIGIN: usize = 8;
const TYPING_INTERVAL_SECS: u64 = 4;

#[async_trait::async_trait]
pub(crate) trait ChannelSink: Send + Sync {
    fn max_reply_chars(&self) -> usize;

    fn chunk_delay(&self) -> Duration {
        Duration::ZERO
    }

    async fn send_reply(
        &self,
        target: &ReplyTarget,
        text: &str,
        chunk_index: usize,
    ) -> Result<Option<String>, ExtensionError>;

    async fn send_typing(&self, _target: &ReplyTarget) -> Result<(), ExtensionError> {
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AccessPolicy {
    pub(crate) allow_all_private: bool,
    pub(crate) allow_all_groups: bool,
    pub(crate) allow_all_guilds: bool,
    pub(crate) allowed_user_ids: Vec<String>,
    pub(crate) allowed_group_ids: Vec<String>,
    pub(crate) allowed_channel_ids: Vec<String>,
    pub(crate) allowed_chat_ids: Vec<String>,
    pub(crate) allowed_origins: Vec<String>,
    pub(crate) group_require_mention: bool,
    pub(crate) wake_prefixes: Vec<String>,
}

impl AccessPolicy {
    pub(crate) fn from_telegram(cfg: &TelegramChannelConfig) -> Self {
        Self {
            allow_all_private: cfg.allow_all_chats,
            allow_all_groups: cfg.allow_all_chats,
            allow_all_guilds: false,
            allowed_user_ids: Vec::new(),
            allowed_group_ids: Vec::new(),
            allowed_channel_ids: Vec::new(),
            allowed_chat_ids: cfg.allowed_chat_ids.clone(),
            allowed_origins: cfg.allowed_origins.clone(),
            group_require_mention: cfg.group_require_mention,
            wake_prefixes: cfg.wake_prefixes.clone(),
        }
    }

    pub(crate) fn from_qq(cfg: &QqChannelConfig) -> Self {
        Self {
            allow_all_private: cfg.allow_all_private,
            allow_all_groups: cfg.allow_all_groups,
            allow_all_guilds: false,
            allowed_user_ids: cfg.allowed_user_ids.clone(),
            allowed_group_ids: cfg.allowed_group_ids.clone(),
            allowed_channel_ids: Vec::new(),
            allowed_chat_ids: Vec::new(),
            allowed_origins: cfg.allowed_origins.clone(),
            group_require_mention: cfg.group_require_mention,
            wake_prefixes: cfg.wake_prefixes.clone(),
        }
    }

    pub(crate) fn from_qq_official(cfg: &QqOfficialChannelConfig) -> Self {
        Self {
            allow_all_private: cfg.allow_all_private,
            allow_all_groups: cfg.allow_all_groups,
            allow_all_guilds: cfg.allow_all_guilds,
            allowed_user_ids: cfg.allowed_user_ids.clone(),
            allowed_group_ids: cfg.allowed_group_ids.clone(),
            allowed_channel_ids: cfg.allowed_channel_ids.clone(),
            allowed_chat_ids: Vec::new(),
            allowed_origins: cfg.allowed_origins.clone(),
            group_require_mention: cfg.group_require_mention,
            wake_prefixes: cfg.wake_prefixes.clone(),
        }
    }

    pub(crate) fn authorize(&self, envelope: &InboundEnvelope) -> bool {
        let umo = envelope.origin.umo();
        if self.allowed_origins.iter().any(|allowed| allowed == &umo) {
            return true;
        }
        match envelope.origin.chat_kind {
            ChatKind::Direct | ChatKind::GuildDirect => {
                self.allow_all_private
                    || self
                        .allowed_user_ids
                        .iter()
                        .any(|id| id == &envelope.sender_id)
                    || self
                        .allowed_chat_ids
                        .iter()
                        .any(|id| id == &envelope.origin.chat_id)
            },
            ChatKind::Group => {
                self.allow_all_groups
                    || self
                        .allowed_group_ids
                        .iter()
                        .any(|id| id == &envelope.origin.chat_id)
                    || self
                        .allowed_chat_ids
                        .iter()
                        .any(|id| id == &envelope.origin.chat_id)
            },
            ChatKind::GuildChannel => {
                self.allow_all_guilds
                    || self
                        .allowed_channel_ids
                        .iter()
                        .any(|id| id == &envelope.origin.chat_id)
                    || self
                        .allowed_group_ids
                        .iter()
                        .any(|id| id == &envelope.origin.chat_id)
                    || self
                        .allowed_chat_ids
                        .iter()
                        .any(|id| id == &envelope.origin.chat_id)
            },
        }
    }

    pub(crate) fn extract_awake_text(&self, envelope: &InboundEnvelope) -> Option<String> {
        let trimmed = envelope.text.trim();
        if trimmed.is_empty() {
            return None;
        }
        if matches!(
            envelope.origin.chat_kind,
            ChatKind::Direct | ChatKind::GuildDirect
        ) {
            return Some(trimmed.to_owned());
        }

        let stripped = strip_wake_prefix(trimmed, &self.wake_prefixes);
        if !self.group_require_mention || envelope.mentioned_bot {
            let candidate = stripped.unwrap_or(trimmed).trim();
            return (!candidate.is_empty()).then(|| candidate.to_owned());
        }
        stripped
            .map(str::trim)
            .filter(|rest| !rest.is_empty())
            .map(str::to_owned)
    }
}

fn strip_wake_prefix<'a>(text: &'a str, prefixes: &[String]) -> Option<&'a str> {
    prefixes
        .iter()
        .map(|prefix| prefix.trim())
        .filter(|prefix| !prefix.is_empty())
        .find_map(|prefix| text.strip_prefix(prefix))
}

struct OriginLane {
    turn_lock: AsyncMutex<()>,
    queue_permits: Arc<Semaphore>,
}

impl OriginLane {
    fn new() -> Self {
        Self {
            turn_lock: AsyncMutex::new(()),
            queue_permits: Arc::new(Semaphore::new(MAX_QUEUED_PER_ORIGIN)),
        }
    }
}

struct OriginConcurrency {
    global_permits: Arc<Semaphore>,
    lanes: ParkingMutex<HashMap<String, Weak<OriginLane>>>,
}

impl Default for OriginConcurrency {
    fn default() -> Self {
        Self {
            global_permits: Arc::new(Semaphore::new(MAX_GLOBAL_INFLIGHT_TURNS)),
            lanes: ParkingMutex::new(HashMap::new()),
        }
    }
}

impl OriginConcurrency {
    fn get_or_create_lane(&self, umo: &str) -> Arc<OriginLane> {
        let mut lanes = self.lanes.lock();
        if let Some(existing) = lanes.get(umo).and_then(Weak::upgrade) {
            existing
        } else {
            lanes.retain(|_, weak| weak.strong_count() > 0);
            let created = Arc::new(OriginLane::new());
            lanes.insert(umo.to_owned(), Arc::downgrade(&created));
            created
        }
    }

    fn acquire_lane(&self, umo: &str) -> Option<(Arc<OriginLane>, OwnedSemaphorePermit)> {
        let lane = self.get_or_create_lane(umo);
        let queue_permit = Arc::clone(&lane.queue_permits).try_acquire_owned().ok()?;
        Some((lane, queue_permit))
    }
}

struct TurnReply {
    text: String,
    user_message_id: Option<String>,
    assistant_message_id: Option<String>,
}

pub(crate) struct ChannelRouter {
    sessions: SessionStore,
    message_store: Arc<ChannelMessageStore>,
    session_control: SessionControlClient,
    services: Option<ServiceClient>,
    concurrency: OriginConcurrency,
    status: Arc<ChannelStatusTracker>,
}

impl ChannelRouter {
    pub(crate) fn with_status(
        sessions: SessionStore,
        message_store: Arc<ChannelMessageStore>,
        session_control: SessionControlClient,
        status: Arc<ChannelStatusTracker>,
    ) -> Self {
        Self {
            sessions,
            message_store,
            session_control,
            services: None,
            concurrency: OriginConcurrency::default(),
            status,
        }
    }

    pub(crate) fn with_services(mut self, services: Option<ServiceClient>) -> Self {
        self.services = services;
        self
    }

    pub(crate) fn message_store(&self) -> &Arc<ChannelMessageStore> {
        &self.message_store
    }

    pub(crate) async fn on_session_deleted(&self, session_id: &str) -> Result<(), ExtensionError> {
        let mut first_error = None;
        for account_scope in self.sessions.remove_by_session_id(session_id) {
            if let Err(error) = self.sessions.persist_account(account_scope).await
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        if let Err(error) = self
            .message_store
            .delete_session_async(session_id.to_owned())
            .await
            && first_error.is_none()
        {
            first_error = Some(error);
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub(crate) fn list_sessions(&self) -> Vec<ChannelSessionBinding> {
        self.sessions.list_all()
    }

    pub(crate) fn session_count(&self) -> usize {
        self.sessions.len()
    }

    pub(crate) async fn unbind_session(
        &self,
        account_scope: &str,
        umo: &str,
        dispose_session: bool,
    ) -> Result<Option<String>, ExtensionError> {
        let lane = self.concurrency.get_or_create_lane(umo);
        let _turn_guard = lane.turn_lock.lock().await;
        let Some(session_id) = self.sessions.remove(account_scope, umo) else {
            return Ok(None);
        };
        if dispose_session
            && let Err(error) = self
                .session_control
                .dispose_root(HostSessionTargetRequest {
                    target_session_id: session_id.clone(),
                })
                .await
        {
            tracing::warn!(
                extension_id = EXTENSION_ID,
                umo = %umo,
                session_id = %session_id,
                error = %error,
                "failed to dispose unbound channel root session"
            );
        }
        self.sessions
            .persist_account(account_scope.to_owned())
            .await?;
        Ok(Some(session_id))
    }

    pub(crate) fn dispatch_background(
        self: &Arc<Self>,
        tasks: &ExtensionTasks,
        policy: AccessPolicy,
        sink: Arc<dyn ChannelSink>,
        envelope: InboundEnvelope,
    ) {
        let Some(awake_text) = self.admit_inbound(&policy, &envelope) else {
            return;
        };
        let umo = envelope.origin.umo();
        let Some((lane, queue_permit)) = self.concurrency.acquire_lane(&umo) else {
            tracing::warn!(
                extension_id = EXTENSION_ID,
                umo = %umo,
                "dropped inbound message because per-origin queue is full"
            );
            return;
        };

        let router = Arc::clone(self);
        let shutdown = tasks.cancellation();
        tasks.spawn("channel-inbound", async move {
            let _queue_permit = queue_permit;
            let _turn_guard = tokio::select! {
                () = shutdown.cancelled() => return,
                guard = lane.turn_lock.lock() => guard,
            };
            let _global_permit = tokio::select! {
                () = shutdown.cancelled() => return,
                permit = Arc::clone(&router.concurrency.global_permits).acquire_owned() => match permit {
                    Ok(permit) => permit,
                    Err(_) => return,
                },
            };
            if let Err(error) = router
                .process_authorized(sink.as_ref(), &envelope, awake_text, &shutdown)
                .await
            {
                tracing::warn!(
                    extension_id = EXTENSION_ID,
                    umo = %umo,
                    error = %error,
                    "channel inbound message handling failed"
                );
            }
        });
    }

    #[cfg(test)]
    pub(crate) async fn handle_inbound(
        &self,
        policy: &AccessPolicy,
        sink: &dyn ChannelSink,
        envelope: InboundEnvelope,
        shutdown: &CancellationToken,
    ) -> Result<(), ExtensionError> {
        let Some(awake_text) = self.admit_inbound(policy, &envelope) else {
            return Ok(());
        };
        self.process_authorized(sink, &envelope, awake_text, shutdown)
            .await
    }

    fn admit_inbound(&self, policy: &AccessPolicy, envelope: &InboundEnvelope) -> Option<String> {
        if !policy.authorize(envelope) {
            self.status.record_rejected(envelope);
            tracing::warn!(
                extension_id = EXTENSION_ID,
                umo = %envelope.origin.umo(),
                chat_id = %envelope.origin.chat_id,
                sender_id = %envelope.sender_id,
                "ignored message from unauthorized channel origin"
            );
            return None;
        }
        let awake = policy.extract_awake_text(envelope)?;
        self.status.record_inbound(envelope.origin.platform);
        Some(awake)
    }

    async fn process_authorized(
        &self,
        sink: &dyn ChannelSink,
        envelope: &InboundEnvelope,
        awake_text: String,
        shutdown: &CancellationToken,
    ) -> Result<(), ExtensionError> {
        let target = envelope.reply_target();
        if let Some(command) = parse_channel_command(&awake_text) {
            let reply = self.execute_command(command, envelope).await?;
            self.deliver_reply(sink, &target, &reply, shutdown).await?;
            return Ok(());
        }

        let session_id = self.session_for_origin(envelope).await?;
        let Some(reply) = self
            .run_turn_with_typing(sink, &target, session_id.clone(), awake_text, shutdown)
            .await
        else {
            return Ok(());
        };
        if let Some(user_message_id) = reply.user_message_id {
            self.record_bindings_best_effort(vec![NewChannelMessageBinding {
                session_id: session_id.clone(),
                message_id: user_message_id,
                direction: MessageDirection::Inbound,
                origin: envelope.origin.clone(),
                platform_message_id: envelope.message_id.clone(),
                sender_id: (!envelope.sender_id.is_empty()).then(|| envelope.sender_id.clone()),
                reply_to_platform_message_id: None,
                chunk_index: 0,
            }])
            .await;
        }
        if shutdown.is_cancelled() {
            return Ok(());
        }
        let sent_chunks = self
            .deliver_reply(sink, &target, &reply.text, shutdown)
            .await?;
        if let Some(assistant_message_id) = reply.assistant_message_id
            && !sent_chunks.is_empty()
        {
            let bindings = sent_chunks
                .into_iter()
                .map(
                    |(chunk_index, platform_message_id)| NewChannelMessageBinding {
                        session_id: session_id.clone(),
                        message_id: assistant_message_id.clone(),
                        direction: MessageDirection::Outbound,
                        origin: target.origin.clone(),
                        platform_message_id,
                        sender_id: target.self_id.clone(),
                        reply_to_platform_message_id: target.reply_to_message_id.clone(),
                        chunk_index: u32::try_from(chunk_index).unwrap_or(u32::MAX),
                    },
                )
                .collect();
            self.record_bindings_best_effort(bindings).await;
        }
        Ok(())
    }

    async fn record_bindings_best_effort(&self, bindings: Vec<NewChannelMessageBinding>) {
        if let Err(error) = self.message_store.record_many_async(bindings).await {
            tracing::warn!(
                extension_id = EXTENSION_ID,
                error = %error,
                "failed to persist channel message binding"
            );
        }
    }

    async fn deliver_reply(
        &self,
        sink: &dyn ChannelSink,
        target: &ReplyTarget,
        reply: &str,
        shutdown: &CancellationToken,
    ) -> Result<Vec<(usize, Option<String>)>, ExtensionError> {
        let sent_chunks = send_chunked_reply(sink, target, reply, shutdown).await?;
        if !shutdown.is_cancelled() {
            self.status.record_outbound(target.origin.platform);
        }
        Ok(sent_chunks)
    }

    async fn execute_command(
        &self,
        command: ChannelCommand,
        envelope: &InboundEnvelope,
    ) -> Result<String, ExtensionError> {
        let umo = envelope.origin.umo();
        match command {
            ChannelCommand::Help => Ok(help_message()),
            ChannelCommand::Sid => {
                let bound = self
                    .sessions
                    .get(&envelope.account_scope, &umo)
                    .unwrap_or_else(|| "none".to_owned());
                Ok(format!(
                    "UMO: {umo}\nchatId: {}\nsenderId: {}\nsessionId: {bound}",
                    envelope.origin.chat_id, envelope.sender_id
                ))
            },
            ChannelCommand::New => self.reset_session(envelope, &umo).await,
            ChannelCommand::Status => self.session_status_text(envelope, &umo).await,
            ChannelCommand::Fork => self.fork_active_session(envelope, &umo).await,
        }
    }

    async fn reset_session(
        &self,
        envelope: &InboundEnvelope,
        umo: &str,
    ) -> Result<String, ExtensionError> {
        let previous = self.sessions.remove(&envelope.account_scope, umo);
        if let Some(session_id) = previous.as_ref() {
            if let Err(error) = self
                .session_control
                .dispose_root(HostSessionTargetRequest {
                    target_session_id: session_id.clone(),
                })
                .await
            {
                tracing::warn!(
                    extension_id = EXTENSION_ID,
                    umo = %umo,
                    session_id = %session_id,
                    error = %error,
                    "failed to dispose old channel root session on /new"
                );
            }
            self.sessions
                .persist_account(envelope.account_scope.clone())
                .await?;
            Ok(format!(
                "Cleared session {session_id}. Send your next message to start a new AstrCode \
                 session."
            ))
        } else {
            Ok("No active AstrCode session was bound. Send a message to start one.".to_owned())
        }
    }

    async fn session_status_text(
        &self,
        envelope: &InboundEnvelope,
        umo: &str,
    ) -> Result<String, ExtensionError> {
        let Some(session_id) = self.sessions.get(&envelope.account_scope, umo) else {
            return Ok(format!(
                "UMO: {umo}\nNo active AstrCode session yet. Send any message to start one."
            ));
        };

        match self
            .session_control
            .root_state(HostSessionTargetRequest {
                target_session_id: session_id.clone(),
            })
            .await
        {
            Ok(status) => Ok(format_session_status(&session_id, &status)),
            Err(error) => Ok(format!(
                "Bound session {session_id} is unavailable ({error}). Use /new or send a message \
                 to start a new session."
            )),
        }
    }

    async fn fork_active_session(
        &self,
        envelope: &InboundEnvelope,
        umo: &str,
    ) -> Result<String, ExtensionError> {
        let Some(source_session_id) = self.sessions.get(&envelope.account_scope, umo) else {
            return Ok(
                "No active AstrCode session to fork. Send a message first to start one.".to_owned(),
            );
        };
        if !self.cached_session_alive(&source_session_id).await {
            return Ok(format!(
                "Session {source_session_id} is no longer active. Use /new or send a message to \
                 create a fresh session."
            ));
        }

        let forked = self
            .session_control
            .fork_root(HostForkRootSessionRequest {
                source_session_id: source_session_id.clone(),
                at_cursor: None,
            })
            .await
            .map_err(|error| ExtensionError::Internal(format!("fork channel session: {error}")))?;
        self.bind_memory_scope(&forked.session_id, envelope).await?;
        self.sessions
            .set(&envelope.account_scope, umo, forked.session_id.clone());
        self.sessions
            .persist_account(envelope.account_scope.clone())
            .await?;
        Ok(format!(
            "Forked session {source_session_id} -> {}. Subsequent messages in this chat will \
             continue on the forked session.",
            forked.session_id
        ))
    }

    async fn run_turn_with_typing(
        &self,
        sink: &dyn ChannelSink,
        target: &ReplyTarget,
        session_id: String,
        awake_text: String,
        shutdown: &CancellationToken,
    ) -> Option<TurnReply> {
        let submit = self
            .session_control
            .submit_root_turn(HostRootSubmitTurnRequest::new(session_id, awake_text));
        tokio::pin!(submit);

        if let Err(error) = sink.send_typing(target).await {
            tracing::debug!(
                extension_id = EXTENSION_ID,
                umo = %target.origin.umo(),
                error = %error,
                "initial channel typing indicator failed"
            );
        }

        let mut interval = tokio::time::interval(Duration::from_secs(TYPING_INTERVAL_SECS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;

        let result = loop {
            tokio::select! {
                () = shutdown.cancelled() => return None,
                res = &mut submit => break res,
                _ = interval.tick() => {
                    if let Err(error) = sink.send_typing(target).await {
                        tracing::debug!(
                            extension_id = EXTENSION_ID,
                            umo = %target.origin.umo(),
                            error = %error,
                            "channel typing refresh failed"
                        );
                    }
                },
            }
        };

        Some(match result {
            Ok(HostSubmitTurnOutput::Completed {
                content,
                user_message_id,
                assistant_message_id,
            }) => TurnReply {
                text: content,
                user_message_id,
                assistant_message_id,
            },
            Ok(HostSubmitTurnOutput::Backgrounded { task_id, .. }) => TurnReply {
                text: format!("AstrCode task started in background: {task_id}"),
                user_message_id: None,
                assistant_message_id: None,
            },
            Err(error) => {
                tracing::warn!(
                    extension_id = EXTENSION_ID,
                    umo = %target.origin.umo(),
                    error = %error,
                    "channel turn execution failed"
                );
                TurnReply {
                    text: "AstrCode failed to handle the message. Please try again later."
                        .to_owned(),
                    user_message_id: None,
                    assistant_message_id: None,
                }
            },
        })
    }

    async fn session_for_origin(
        &self,
        envelope: &InboundEnvelope,
    ) -> Result<String, ExtensionError> {
        let umo = envelope.origin.umo();
        if let Some(session_id) = self.sessions.get(&envelope.account_scope, &umo) {
            if self.cached_session_alive(&session_id).await {
                return Ok(session_id);
            }
            self.sessions.remove(&envelope.account_scope, &umo);
        }

        let handle = self
            .session_control
            .create_root(HostCreateRootSessionRequest::default())
            .await
            .map_err(|error| {
                ExtensionError::Internal(format!("create channel session: {error}"))
            })?;
        self.bind_memory_scope(&handle.session_id, envelope).await?;
        self.sessions
            .set(&envelope.account_scope, &umo, handle.session_id.clone());
        self.sessions
            .persist_account(envelope.account_scope.clone())
            .await?;
        Ok(handle.session_id)
    }

    async fn bind_memory_scope(
        &self,
        session_id: &str,
        envelope: &InboundEnvelope,
    ) -> Result<(), ExtensionError> {
        let Some(ref services) = self.services else {
            return Ok(());
        };
        let Ok(key) = ServiceKey::new("memory.session.bind", 1) else {
            return Ok(());
        };
        let umo = envelope.origin.umo();
        let is_group = matches!(
            envelope.origin.chat_kind,
            ChatKind::Group | ChatKind::GuildChannel
        );
        let (namespace, chat_kind, primary_subject) = if is_group {
            (format!("group:{umo}"), "group", format!("group:{umo}"))
        } else {
            ("owner".to_owned(), "direct", "owner".to_owned())
        };
        let payload = serde_json::json!({
            "sessionId": session_id,
            "namespace": namespace,
            "overlayScopes": [],
            "chatKind": chat_kind,
            "primarySubject": primary_subject,
        });
        if let Err(error) = services.invoke(&key, payload).await {
            let is_absent = matches!(
                error.code_enum(),
                Some(
                    astrcode_extension_sdk::WireErrorCode::BackendUnavailable
                        | astrcode_extension_sdk::WireErrorCode::ContextUnavailable
                        | astrcode_extension_sdk::WireErrorCode::UnknownHandler
                )
            );
            if is_absent {
                tracing::debug!(
                    extension_id = EXTENSION_ID,
                    session_id,
                    %error,
                    "optional memory.session.bind@1 skipped"
                );
            } else if is_group {
                // 群聊必须 fail-closed：若 memory 扩展在线但绑定失败，放行会让群聊回退到私有
                // `owner` 命名空间，导致私密记忆泄露给外部群成员。
                tracing::error!(
                    extension_id = EXTENSION_ID,
                    session_id,
                    namespace,
                    %error,
                    "group chat memory.session.bind@1 failed; refusing unbound session"
                );
                return Err(ExtensionError::Internal(format!(
                    "bind group chat memory scope: {error}"
                )));
            } else {
                tracing::warn!(
                    extension_id = EXTENSION_ID,
                    session_id,
                    namespace,
                    %error,
                    "memory.session.bind@1 failed"
                );
            }
        }
        Ok(())
    }

    async fn cached_session_alive(&self, session_id: &str) -> bool {
        matches!(
            self.session_control
                .root_state(HostSessionTargetRequest {
                    target_session_id: session_id.to_owned(),
                })
                .await,
            Ok(status) if status.lifecycle == SessionLifecycleStateDto::Active
        )
    }
}

async fn send_chunked_reply(
    sink: &dyn ChannelSink,
    target: &ReplyTarget,
    text: &str,
    shutdown: &CancellationToken,
) -> Result<Vec<(usize, Option<String>)>, ExtensionError> {
    let chunks = split_reply(text, sink.max_reply_chars());
    let total = chunks.len();
    let chunk_delay = sink.chunk_delay();
    let mut sent = Vec::with_capacity(total);

    for (index, chunk) in chunks.into_iter().enumerate() {
        let platform_message_id = sink.send_reply(target, &chunk, index).await?;
        sent.push((index, platform_message_id));
        if index + 1 < total
            && !chunk_delay.is_zero()
            && !sleep_or_cancel(shutdown, chunk_delay).await
        {
            return Ok(sent);
        }
    }
    Ok(sent)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelCommand {
    Help,
    Sid,
    New,
    Status,
    Fork,
}

fn parse_channel_command(text: &str) -> Option<ChannelCommand> {
    let token = text.split_whitespace().next()?;
    let cmd = token.split('@').next()?;
    match cmd {
        "/start" | "/help" => Some(ChannelCommand::Help),
        "/sid" => Some(ChannelCommand::Sid),
        "/new" | "/reset" => Some(ChannelCommand::New),
        "/status" => Some(ChannelCommand::Status),
        "/fork" => Some(ChannelCommand::Fork),
        _ => None,
    }
}

fn help_message() -> String {
    "AstrCode is ready. Send a coding request or question, and I will run it in the configured \
     workspace.\n\nCommands:\n/help - Show usage and commands\n/sid - Show current UMO and bound \
     session\n/new (/reset) - Reset and start a fresh session\n/status - Show current session \
     status\n/fork - Fork the current session into a new branch"
        .to_owned()
}

fn format_session_status(session_id: &str, status: &HostSessionStateOutput) -> String {
    let lifecycle = match status.lifecycle {
        SessionLifecycleStateDto::Active => "active",
        SessionLifecycleStateDto::Recycled => "recycled",
    };
    let phase = match status.phase {
        SessionPhaseDto::Idle => "idle",
        SessionPhaseDto::Thinking => "thinking",
        SessionPhaseDto::Streaming => "streaming",
        SessionPhaseDto::CallingTool => "calling_tool",
        SessionPhaseDto::Compacting => "compacting",
        SessionPhaseDto::Error => "error",
    };
    format!(
        "Session: {session_id}\nLifecycle: {lifecycle}\nPhase: {phase}\nQueued inputs: \
         {}\nMessages: {}",
        status.queued_inputs, status.message_count
    )
}
