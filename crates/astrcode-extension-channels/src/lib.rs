//! Bundled external channel extension (Telegram Bot API, QQ OneBot v11 & QQ Official Bot).
//!
//! Channel-specific transport, config, and runtime state live in this crate.
//! The host grants only the input-delivery and network capabilities needed by channels.

mod chunking;
mod config;
mod http_api;
mod message_store;
mod origin;
mod qq;
mod qq_official;
mod router;
mod service;
mod session_store;
mod status;
mod telegram;

use std::sync::Arc;

use astrcode_extension_sdk::{
    builder::manifest,
    extension::{
        DependencyKind, Extension, ExtensionCall, ExtensionCapability, ExtensionConfig,
        ExtensionConfigUpdate, ExtensionError, ExtensionHttpMethod, ExtensionHttpRoute,
        ExtensionManifest, ExtensionStartContext, ExtensionStopContext, HookMode, HookResult,
        LifecycleContext, LifecycleEvent, LifecycleHandler, PreparedProviderContribution,
        PreparedProviderEffect, PromptBuildContext, PromptBuildHandler, PromptContributions,
        ProviderContext, ProviderContributionHandler, ProviderContributionId,
        ProviderSettlementContext, Registrar, ServiceKey, WorkbenchAsset, WorkbenchView,
    },
    llm::LlmMessage,
};
use http_api::{ChannelsHttpHandler, ChannelsRuntime};
use message_store::ChannelMessageStore;
use parking_lot::Mutex as ParkingMutex;
use qq::transport::OneBotConnectionHub;
use router::ChannelRouter;
use session_store::SessionStore;
use status::ChannelStatusTracker;
use telegram::api::HttpTelegramApi;

pub(crate) const EXTENSION_ID: &str = "astrcode-channels";

pub fn extension() -> Arc<dyn Extension> {
    Arc::new(ChannelsExtension::new())
}

/// Validate a candidate configuration without constructing extension runtime state.
pub fn validate_config(config: &ExtensionConfig) -> Result<(), ExtensionError> {
    config::load_and_validate_config(config).map(|_| ())
}

struct ChannelsExtension {
    runtime: Arc<ParkingMutex<Option<Arc<ChannelsRuntime>>>>,
}

impl ChannelsExtension {
    fn new() -> Self {
        Self {
            runtime: Arc::new(ParkingMutex::new(None)),
        }
    }
}

struct ChannelsSessionDeletedHandler {
    runtime: Arc<ParkingMutex<Option<Arc<ChannelsRuntime>>>>,
}

#[async_trait::async_trait]
impl LifecycleHandler for ChannelsSessionDeletedHandler {
    async fn handle(&self, ctx: LifecycleContext) -> Result<HookResult, ExtensionError> {
        let runtime = self.runtime.lock().as_ref().map(Arc::clone);
        if let Some(rt) = runtime {
            rt.router
                .on_session_deleted(ctx.session_id().as_str())
                .await?;
        }
        Ok(HookResult::Allow)
    }
}

struct ChannelsPromptBuildHandler {
    runtime: Arc<ParkingMutex<Option<Arc<ChannelsRuntime>>>>,
}

#[async_trait::async_trait]
impl PromptBuildHandler for ChannelsPromptBuildHandler {
    async fn handle(&self, ctx: PromptBuildContext) -> Result<PromptContributions, ExtensionError> {
        let runtime = self.runtime.lock().as_ref().map(Arc::clone);
        let Some(rt) = runtime else {
            return Ok(PromptContributions::default());
        };
        let mut contributions = PromptContributions::default();
        if let Some(prompt) = rt
            .router
            .build_prompt_for_session(ctx.session_id().as_str())
            .await
        {
            contributions.system_prompts.push(prompt);
        }
        Ok(contributions)
    }
}

struct ChannelsProviderContributionHandler {
    runtime: Arc<ParkingMutex<Option<Arc<ChannelsRuntime>>>>,
}

#[async_trait::async_trait]
impl ProviderContributionHandler for ChannelsProviderContributionHandler {
    async fn prepare(
        &self,
        ctx: ProviderContext,
    ) -> Result<Option<PreparedProviderContribution>, ExtensionError> {
        let runtime = self.runtime.lock().as_ref().map(Arc::clone);
        let Some(rt) = runtime else {
            return Ok(None);
        };
        let Some(recalled) = rt.router.take_staged_recall(ctx.session_id().as_str()) else {
            return Ok(None);
        };
        // Use `AppendMessages` (NEVER `ReplaceMessages`) to preserve ConversationPrefix cache.
        Ok(Some(PreparedProviderContribution::new(
            ProviderContributionId::new(format!("channels-l2-{}", ctx.request_id().as_str())),
            PreparedProviderEffect::AppendMessages(vec![LlmMessage::user(recalled)]),
        )))
    }

    async fn acknowledge(&self, _ctx: ProviderSettlementContext) -> Result<(), ExtensionError> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl Extension for ChannelsExtension {
    fn manifest(&self) -> ExtensionManifest {
        let mut builder = manifest(EXTENSION_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .description(env!("CARGO_PKG_DESCRIPTION"))
            .capability(ExtensionCapability::InputDelivery)
            .capability(ExtensionCapability::ProviderRequest)
            .capability(ExtensionCapability::NetworkClient)
            .capability(ExtensionCapability::AuthenticatedHttp);
        for svc in [
            "memory.context.bind",
            "memory.recall",
            "memory.profile.get",
            "memory.ingest",
        ] {
            if let Ok(key) = ServiceKey::new(svc, 2) {
                builder = builder.dependency(key, DependencyKind::Optional);
            }
        }
        builder.build()
    }

    fn register(&self, registrar: &mut Registrar) {
        for key in [service::SVC_MESSAGE_BATCH_GET, service::SVC_MESSAGE_RESOLVE] {
            registrar.service(
                key,
                Arc::new(service::ChannelsMessageService {
                    key,
                    runtime: Arc::clone(&self.runtime),
                }),
            );
        }
        registrar.on_prompt_build(
            0,
            Arc::new(ChannelsPromptBuildHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );
        registrar.on_provider_contribution(
            40,
            Arc::new(ChannelsProviderContributionHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );
        registrar.on_lifecycle(
            LifecycleEvent::SessionDeleted,
            HookMode::NonBlocking,
            0,
            Arc::new(ChannelsSessionDeletedHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );

        let handler = Arc::new(ChannelsHttpHandler::new(Arc::clone(&self.runtime)));
        registrar.http_route(
            ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/status")
                .description("Query live runtime status and counters for configured channels"),
            handler.clone(),
        );
        registrar.http_route(
            ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/sessions")
                .description("List active UMO-to-session bindings"),
            handler.clone(),
        );
        registrar.http_route(
            ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/sessions/unbind")
                .description("Unbind a channel UMO session mapping"),
            handler.clone(),
        );
        registrar.http_route(
            ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/rejected")
                .description("List recently rejected unauthorized channel origins"),
            handler.clone(),
        );
        registrar.http_route(
            ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Delete, "/rejected")
                .description("Clear the rejected channel origins log"),
            handler.clone(),
        );
        registrar.http_route(
            ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/test")
                .description("Test connectivity and credentials for a channel"),
            handler,
        );
        registrar.workbench_view(
            WorkbenchView::webview("channels", "消息平台", "/index.html")
                .icon("radio")
                .order(10),
        );
        registrar.workbench_asset(WorkbenchAsset::html(
            "/index.html",
            include_str!("../ui/index.html"),
        ));
        registrar.workbench_asset(WorkbenchAsset::js("/app.js", include_str!("../ui/app.js")));
    }

    fn validate_config(&self, config: &ExtensionConfig) -> Result<(), ExtensionError> {
        validate_config(config)
    }

    async fn config_view(
        &self,
        raw: &serde_json::Value,
        enabled: bool,
    ) -> Option<serde_json::Value> {
        Some(config::config_view(raw, enabled))
    }

    async fn apply_config_update(
        &self,
        current: &mut serde_json::Value,
        patch: &serde_json::Value,
        currently_enabled: bool,
    ) -> Option<Result<ExtensionConfigUpdate, ExtensionError>> {
        Some(config::apply_config_update(
            current,
            patch,
            currently_enabled,
        ))
    }

    async fn start(&self, ctx: ExtensionStartContext) -> Result<(), ExtensionError> {
        let config = config::load_and_validate_config(ctx.config())?;
        let session_control = ctx.host().session_control().map_err(|error| {
            ExtensionError::Internal(format!(
                "channels extension requires the input-delivery host API: {error}"
            ))
        })?;

        let sessions = SessionStore::load(ctx.paths().global_data_dir())?;
        let message_store = Arc::new(ChannelMessageStore::open(ctx.paths().global_data_dir())?);
        let status = Arc::new(ChannelStatusTracker::new(&config));
        let qq_hub = Arc::new(OneBotConnectionHub::default());
        let router = Arc::new(
            ChannelRouter::with_status(
                sessions,
                message_store,
                session_control,
                Arc::clone(&status),
            )
            .with_services(ctx.host().services().ok())
            .with_owner_identities(config.owner_identities.clone()),
        );

        if config.telegram.enabled {
            let api = Arc::new(HttpTelegramApi::new());
            ctx.tasks().spawn(
                "telegram-channel-poll",
                telegram::poll_telegram(
                    config.telegram.clone(),
                    api,
                    Arc::clone(&router),
                    Arc::clone(&status),
                    ctx.tasks().clone(),
                    ctx.cancellation().clone(),
                ),
            );
        }

        if config.qq.enabled {
            ctx.tasks().spawn(
                "qq-onebot-channel",
                qq::run_qq(
                    config.qq.clone(),
                    Arc::clone(&qq_hub),
                    Arc::clone(&router),
                    Arc::clone(&status),
                    ctx.tasks().clone(),
                    ctx.cancellation().clone(),
                ),
            );
        }

        if config.qq_official.enabled {
            ctx.tasks().spawn(
                "qq-official-channel",
                qq_official::run_qq_official(
                    config.qq_official.clone(),
                    Arc::clone(&router),
                    Arc::clone(&status),
                    ctx.tasks().clone(),
                    ctx.cancellation().clone(),
                ),
            );
        }

        ctx.tasks().spawn(
            "channels-pending-ingest-sweeper",
            Arc::clone(&router).run_pending_ingest_sweeper(ctx.cancellation().clone()),
        );

        *self.runtime.lock() = Some(Arc::new(ChannelsRuntime {
            config: config.clone(),
            router,
            status,
            qq_hub,
        }));
        tracing::info!(
            extension_id = EXTENSION_ID,
            telegram_enabled = config.telegram.enabled,
            qq_enabled = config.qq.enabled,
            qq_official_enabled = config.qq_official.enabled,
            "channels runtime started"
        );
        Ok(())
    }

    async fn stop(&self, _: ExtensionStopContext) -> Result<(), ExtensionError> {
        let runtime = self.runtime.lock().take();
        if let Some(rt) = runtime {
            match tokio::time::timeout(
                router::PENDING_INGEST_STOP_FLUSH_TIMEOUT,
                rt.router.flush_all_pending_ingests(),
            )
            .await
            {
                Ok(flushed) if flushed > 0 => {
                    tracing::info!(
                        extension_id = EXTENSION_ID,
                        flushed_sessions = flushed,
                        "flushed pending channel memory ingests during stop"
                    );
                },
                Ok(_) => {},
                Err(_) => {
                    tracing::warn!(
                        extension_id = EXTENSION_ID,
                        timeout_secs = router::PENDING_INGEST_STOP_FLUSH_TIMEOUT.as_secs(),
                        "timed out flushing pending channel memory ingests during stop"
                    );
                },
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        path::PathBuf,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use astrcode_extension_sdk::{
        WireErrorCode,
        extension::internal::{extension_config, extension_tasks},
        host::{
            HostError, HostOperation,
            internal::{HostInvoker, HostScope, extension_host},
        },
        wire::session::{
            HostCreateRootSessionRequest, HostForkRootSessionRequest, HostRootSubmitTurnRequest,
            HostSessionStateOutput, HostSessionTargetRequest, HostSubmitTurnOutput,
            SessionLifecycleStateDto, SessionPhaseDto,
        },
    };
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio_tungstenite::{
        accept_hdr_async, connect_async,
        tungstenite::{
            ClientRequestBuilder, Message,
            handshake::server::{ErrorResponse, Request, Response},
            http::Uri,
        },
    };
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        config::{
            QqChannelConfig, QqOfficialChannelConfig, QqOfficialTransportMode, QqTransportMode,
            TelegramChannelConfig, load_and_validate_config, resolve_bot_token,
        },
        origin::{ChannelOrigin, ChannelPlatform, ChatKind, InboundEnvelope, ReplyTarget},
        qq::{
            QqSink,
            protocol::{OneBotFrame, build_send_action, decode_inbound, parse_frame},
            transport::{
                OneBotConnectionHub, QqDispatchContext, run_forward_ws_once,
                run_reverse_ws_with_listener,
            },
        },
        qq_official::{
            QqOfficialSink,
            api::{HttpQqOfficialApi, QqOfficialApi},
            crypto::{sign_webhook_payload_for_test, verify_webhook_signature},
            protocol::{QqOfficialError, build_send_request, decode_dispatch_event},
            transport::{
                GatewayResumeState, QqOfficialDispatchContext, run_webhook_with_listener,
                run_websocket_once,
            },
        },
        router::{AccessPolicy, ChannelSink},
        status::ChannelStatusTracker,
        telegram::{
            TelegramSink,
            api::{
                TelegramApi, TelegramBotCommand, TelegramError, TelegramUpdate, inbound_message,
                telegram_bot_fingerprint,
            },
        },
    };

    #[derive(Default)]
    struct FakeTelegram {
        sent: Mutex<Vec<(String, String)>>,
        typing: Mutex<Vec<String>>,
        commands: Mutex<Vec<TelegramBotCommand>>,
    }

    #[async_trait::async_trait]
    impl TelegramApi for FakeTelegram {
        async fn get_updates(
            &self,
            _: &str,
            _: Option<i64>,
            _: u64,
            _: u64,
        ) -> Result<Vec<TelegramUpdate>, TelegramError> {
            Ok(Vec::new())
        }

        async fn send_message(
            &self,
            _: &str,
            chat_id: &str,
            text: &str,
            _: u64,
        ) -> Result<Option<String>, TelegramError> {
            let mut sent = self.sent.lock().unwrap();
            sent.push((chat_id.to_string(), text.to_string()));
            Ok(Some(format!("tg-out-{}", sent.len())))
        }

        async fn set_commands(
            &self,
            _: &str,
            commands: Vec<TelegramBotCommand>,
            _: u64,
        ) -> Result<(), TelegramError> {
            *self.commands.lock().unwrap() = commands;
            Ok(())
        }

        async fn send_chat_action(
            &self,
            _: &str,
            chat_id: &str,
            _: &str,
            _: u64,
        ) -> Result<(), TelegramError> {
            self.typing.lock().unwrap().push(chat_id.to_string());
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeSessionHost {
        root_creates: Mutex<usize>,
        root_forks: Mutex<usize>,
        root_disposes: Mutex<Vec<String>>,
        disposed_sessions: Mutex<HashSet<String>>,
        submitted_prompts: Mutex<Vec<(String, String)>>,
        turn_delay_ms: Mutex<u64>,
        active_turns: AtomicUsize,
        max_concurrent_turns: AtomicUsize,
        turn_counter: AtomicUsize,
        emit_message_ids: Mutex<bool>,
    }

    #[async_trait::async_trait]
    impl HostInvoker for FakeSessionHost {
        async fn invoke(&self, operation: HostOperation, input: Value) -> Result<Value, HostError> {
            match operation {
                HostOperation::SessionRootCreate => {
                    let _req: HostCreateRootSessionRequest = serde_json::from_value(input).unwrap();
                    let mut creates = self.root_creates.lock().unwrap();
                    *creates += 1;
                    Ok(json!({ "session_id": format!("session-{creates}") }))
                },
                HostOperation::SessionRootSubmitTurn => {
                    let request: HostRootSubmitTurnRequest = serde_json::from_value(input).unwrap();
                    let active = self.active_turns.fetch_add(1, Ordering::SeqCst) + 1;
                    self.max_concurrent_turns
                        .fetch_max(active, Ordering::SeqCst);
                    let delay_ms = *self.turn_delay_ms.lock().unwrap();
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    self.active_turns.fetch_sub(1, Ordering::SeqCst);
                    self.submitted_prompts
                        .lock()
                        .unwrap()
                        .push((request.target_session_id, request.user_prompt.clone()));
                    let turn_seq = self.turn_counter.fetch_add(1, Ordering::SeqCst) + 1;
                    let (user_message_id, assistant_message_id) =
                        if *self.emit_message_ids.lock().unwrap() {
                            (
                                Some(format!("user-msg-{turn_seq}")),
                                Some(format!("asst-msg-{turn_seq}")),
                            )
                        } else {
                            (None, None)
                        };
                    serde_json::to_value(HostSubmitTurnOutput::Completed {
                        content: format!("reply: {}", request.user_prompt),
                        user_message_id,
                        assistant_message_id,
                    })
                    .map_err(|error| {
                        HostError::new(WireErrorCode::SerializationFailed, error.to_string())
                    })
                },
                HostOperation::SessionRootState => {
                    let target: HostSessionTargetRequest = serde_json::from_value(input).unwrap();
                    if self
                        .disposed_sessions
                        .lock()
                        .unwrap()
                        .contains(&target.target_session_id)
                    {
                        return Err(HostError::new(
                            WireErrorCode::SessionNotFound,
                            "session is recycled",
                        ));
                    }
                    serde_json::to_value(HostSessionStateOutput {
                        lifecycle: SessionLifecycleStateDto::Active,
                        phase: SessionPhaseDto::Idle,
                        active_turn_id: None,
                        queued_inputs: 0,
                        message_count: 2,
                    })
                    .map_err(|error| {
                        HostError::new(WireErrorCode::SerializationFailed, error.to_string())
                    })
                },
                HostOperation::SessionRootDispose => {
                    let target: HostSessionTargetRequest = serde_json::from_value(input).unwrap();
                    self.disposed_sessions
                        .lock()
                        .unwrap()
                        .insert(target.target_session_id.clone());
                    self.root_disposes
                        .lock()
                        .unwrap()
                        .push(target.target_session_id);
                    Ok(json!({ "ok": true }))
                },
                HostOperation::SessionRootFork => {
                    let req: HostForkRootSessionRequest = serde_json::from_value(input).unwrap();
                    assert!(!req.source_session_id.is_empty());
                    let mut forks = self.root_forks.lock().unwrap();
                    *forks += 1;
                    Ok(json!({ "session_id": format!("fork-{forks}") }))
                },
                operation => Err(HostError::new(
                    WireErrorCode::InternalError,
                    format!("unexpected operation: {}", operation.wire_name()),
                )),
            }
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    struct TestHarness {
        router: Arc<ChannelRouter>,
        session_host: Arc<FakeSessionHost>,
        telegram: Arc<FakeTelegram>,
        cfg: TelegramChannelConfig,
    }

    impl TestHarness {
        fn new(allowed_chat_ids: &[&str], allow_all_chats: bool) -> Self {
            Self::with_data_dir(allowed_chat_ids, allow_all_chats, None)
        }

        fn with_data_dir(
            allowed_chat_ids: &[&str],
            allow_all_chats: bool,
            data_dir: Option<PathBuf>,
        ) -> Self {
            let session_host = Arc::new(FakeSessionHost::default());
            let host = extension_host(
                session_host.clone(),
                HostScope::new(
                    [ExtensionCapability::InputDelivery],
                    [
                        HostOperation::SessionRootCreate,
                        HostOperation::SessionRootSubmitTurn,
                        HostOperation::SessionRootState,
                        HostOperation::SessionRootDispose,
                        HostOperation::SessionRootFork,
                    ],
                    false,
                    true,
                ),
            );
            let session_control = host.session_control().unwrap();
            let telegram = Arc::new(FakeTelegram::default());
            let sessions = SessionStore::load(data_dir.as_deref()).unwrap();
            let message_store = Arc::new(ChannelMessageStore::open(data_dir.as_deref()).unwrap());
            let router = Arc::new(ChannelRouter::with_status(
                sessions,
                message_store,
                session_control,
                Arc::new(crate::status::ChannelStatusTracker::default()),
            ));
            let cfg = TelegramChannelConfig {
                enabled: true,
                bot_token: Some("token".into()),
                allowed_chat_ids: allowed_chat_ids
                    .iter()
                    .map(|chat_id| (*chat_id).into())
                    .collect(),
                allow_all_chats,
                ..Default::default()
            };
            Self {
                router,
                session_host,
                telegram,
                cfg,
            }
        }

        async fn handle(&self, chat_id: &str, text: &str) {
            let sink = TelegramSink::new(self.telegram.clone(), "token".into(), self.cfg.clone());
            let policy = AccessPolicy::from_telegram(&self.cfg);
            let shutdown = CancellationToken::new();
            self.router
                .handle_inbound(
                    &policy,
                    &sink,
                    InboundEnvelope {
                        origin: ChannelOrigin::new(
                            ChannelPlatform::Telegram,
                            "default",
                            ChatKind::Direct,
                            chat_id,
                        ),
                        account_scope: telegram_bot_fingerprint("token"),
                        sender_id: chat_id.to_owned(),
                        message_id: None,
                        self_id: None,
                        mentioned_bot: false,
                        text: text.to_owned(),
                    },
                    &shutdown,
                )
                .await
                .unwrap();
        }

        fn root_create_count(&self) -> usize {
            *self.session_host.root_creates.lock().unwrap()
        }

        fn submitted_prompts(&self) -> Vec<String> {
            self.session_host
                .submitted_prompts
                .lock()
                .unwrap()
                .iter()
                .map(|(_, prompt)| prompt.clone())
                .collect()
        }

        fn sent_messages(&self) -> Vec<(String, String)> {
            self.telegram.sent.lock().unwrap().clone()
        }
    }

    fn env_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    #[test]
    fn qq_config_deserializes_and_validates_modes() {
        let reverse = load_and_validate_config(&extension_config(
            "test",
            json!({
                "qq": {
                    "enabled": true,
                    "mode": "reverseWs",
                    "listenHost": "0.0.0.0",
                    "listenPort": 6199,
                    "wsPath": "/onebot/v11/ws",
                    "accessTokenEnv": "QQ_WS_TOKEN",
                    "allowedUserIds": ["123456"],
                    "allowedGroupIds": ["888888"],
                    "wakePrefixes": ["!ai", "bot "]
                }
            }),
        ))
        .unwrap();
        assert!(reverse.qq.enabled);
        assert_eq!(reverse.qq.mode, QqTransportMode::ReverseWs);
        assert_eq!(reverse.qq.listen_host, "0.0.0.0");
        assert_eq!(reverse.qq.ws_path, "/onebot/v11/ws");
        assert_eq!(reverse.qq.allowed_user_ids, vec!["123456"]);
        assert_eq!(reverse.qq.allowed_group_ids, vec!["888888"]);

        let forward = load_and_validate_config(&extension_config(
            "test",
            json!({
                "qq": {
                    "enabled": true,
                    "mode": "forwardWs",
                    "wsUrl": "ws://127.0.0.1:3001"
                }
            }),
        ))
        .unwrap();
        assert_eq!(forward.qq.mode, QqTransportMode::ForwardWs);
        assert_eq!(forward.qq.ws_url.as_deref(), Some("ws://127.0.0.1:3001"));

        for invalid in [
            json!({ "qq": { "enabled": true, "mode": "forwardWs" } }),
            json!({ "qq": { "enabled": true, "mode": "forwardWs", "wsUrl": "http://127.0.0.1:3001" } }),
            json!({ "qq": { "enabled": true, "mode": "reverseWs", "listenPort": 0 } }),
            json!({ "qq": { "wsPath": "ws" } }),
            json!({ "qq": { "instanceId": "bad/id" } }),
            json!({ "qq": { "maxReplyChars": 0 } }),
        ] {
            assert!(
                load_and_validate_config(&extension_config("test", invalid.clone())).is_err(),
                "expected invalid qq config to be rejected: {invalid}"
            );
        }
    }

    #[tokio::test]
    async fn config_reload_reuses_the_persisted_chat_session() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().to_path_buf();
        let first = TestHarness::with_data_dir(&["42"], false, Some(data_dir.clone()));
        first.handle("42", "first").await;
        assert_eq!(first.root_create_count(), 1);
        drop(first);

        let replacement = TestHarness::with_data_dir(&["42"], false, Some(data_dir));
        replacement.handle("42", "second").await;

        assert_eq!(replacement.root_create_count(), 0);
        assert_eq!(replacement.submitted_prompts(), ["second"]);
    }

    #[test]
    fn unknown_config_shapes_are_rejected() {
        for config in [
            json!({
                "enabled": true,
                "botToken": "x",
                "allowedChatIds": ["1"]
            }),
            json!({ "telegram": { "workingDir": "/removed" } }),
            json!({ "qq": { "workingDir": "/removed" } }),
            json!({ "qqOfficial": { "workingDir": "/removed" } }),
        ] {
            let result = load_and_validate_config(&extension_config("test", config));
            assert!(result.is_err());
        }
    }

    #[test]
    fn inbound_message_extracts_text_message_and_group_mentions() {
        let update: TelegramUpdate = serde_json::from_value(json!({
            "update_id": 12,
            "message": {
                "chat": { "id": 42 },
                "text": " hello "
            }
        }))
        .unwrap();

        let inbound = inbound_message(update, None, "scope").unwrap();
        assert_eq!(inbound.origin.chat_id, "42");
        assert_eq!(inbound.origin.chat_kind, ChatKind::Direct);
        assert_eq!(inbound.text, "hello");

        let group_update: TelegramUpdate = serde_json::from_value(json!({
            "update_id": 13,
            "message": {
                "message_id": 99,
                "from": { "id": 777 },
                "chat": { "id": -1001, "type": "supergroup" },
                "text": "@AstrBot check cargo.toml"
            }
        }))
        .unwrap();
        let group_inbound = inbound_message(group_update, Some("astrbot"), "scope").unwrap();
        assert_eq!(group_inbound.origin.chat_kind, ChatKind::Group);
        assert_eq!(group_inbound.origin.chat_id, "-1001");
        assert_eq!(group_inbound.sender_id, "777");
        assert!(group_inbound.mentioned_bot);
        assert_eq!(group_inbound.text, "check cargo.toml");
    }

    #[test]
    fn bot_token_and_qq_token_support_env_reference() {
        let _guard = env_lock().lock().unwrap();
        assert_eq!(
            TelegramChannelConfig {
                enabled: false,
                bot_token_env: Some("ASTRCODE_TEST_MISSING_TELEGRAM_TOKEN".into()),
                ..Default::default()
            }
            .active_bot_token()
            .unwrap(),
            None
        );
        // SAFETY: tests accessing these variables serialize through `env_lock`.
        unsafe {
            std::env::set_var("ASTRCODE_TEST_TELEGRAM_TOKEN", "token-from-env");
            std::env::set_var("ASTRCODE_TEST_QQ_TOKEN", "qq-secret");
        }
        assert_eq!(
            resolve_bot_token(&TelegramChannelConfig {
                bot_token: Some("env:ASTRCODE_TEST_TELEGRAM_TOKEN".into()),
                ..Default::default()
            })
            .unwrap(),
            "token-from-env"
        );
        assert_eq!(
            resolve_bot_token(&TelegramChannelConfig {
                bot_token: Some(" literal ".into()),
                ..Default::default()
            })
            .unwrap(),
            "literal"
        );
        assert_eq!(
            resolve_bot_token(&TelegramChannelConfig {
                bot_token_env: Some("ASTRCODE_TEST_TELEGRAM_TOKEN".into()),
                ..Default::default()
            })
            .unwrap(),
            "token-from-env"
        );
        assert_eq!(
            QqChannelConfig {
                access_token: Some("env:ASTRCODE_TEST_QQ_TOKEN".into()),
                ..Default::default()
            }
            .resolve_access_token()
            .unwrap()
            .as_deref(),
            Some("qq-secret")
        );
        assert_eq!(
            QqChannelConfig::default().resolve_access_token().unwrap(),
            None
        );
        // SAFETY: tests accessing these variables serialize through `env_lock`.
        unsafe {
            std::env::remove_var("ASTRCODE_TEST_TELEGRAM_TOKEN");
            std::env::remove_var("ASTRCODE_TEST_QQ_TOKEN");
        }
        let missing_tg = resolve_bot_token(&TelegramChannelConfig {
            bot_token: Some("env:ASTRCODE_TEST_TELEGRAM_TOKEN".into()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(
            missing_tg.to_string().contains(
                "missing telegram token environment variable: ASTRCODE_TEST_TELEGRAM_TOKEN"
            )
        );
        let missing_qq = QqChannelConfig {
            access_token_env: Some("ASTRCODE_TEST_QQ_TOKEN".into()),
            ..Default::default()
        }
        .resolve_access_token()
        .unwrap_err();
        assert!(
            missing_qq
                .to_string()
                .contains("missing qq access token environment variable: ASTRCODE_TEST_QQ_TOKEN")
        );
    }

    #[tokio::test]
    async fn inbound_messages_reuse_chat_session() {
        let test = TestHarness::new(&["42"], false);

        test.handle("42", "first").await;
        test.handle("42", "second").await;

        assert_eq!(test.root_create_count(), 1);
        assert_eq!(
            test.submitted_prompts(),
            vec!["first".to_string(), "second".to_string()]
        );
        assert_eq!(
            test.sent_messages(),
            vec![
                ("42".to_string(), "reply: first".to_string()),
                ("42".to_string(), "reply: second".to_string())
            ]
        );
    }

    #[tokio::test]
    async fn telegram_commands_reply_without_session_turn() {
        let test = TestHarness::new(&["42"], false);

        test.handle("42", "/help@my_bot").await;

        assert_eq!(test.root_create_count(), 0);
        assert!(test.submitted_prompts().is_empty());
        let sent = test.sent_messages();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].1.contains("AstrCode is ready"));
        assert!(sent[0].1.contains("/sid"));
    }

    #[tokio::test]
    async fn router_commands_handle_sid_status_fork_and_new() {
        let test = TestHarness::new(&["42"], false);

        test.handle("42", "hello").await;
        test.handle("42", "/sid").await;
        test.handle("42", "/status").await;
        test.handle("42", "/fork").await;
        test.handle("42", "after fork").await;
        test.handle("42", "/new").await;
        test.handle("42", "fresh").await;

        let sent = test.sent_messages();
        assert!(sent[1].1.contains("telegram:default:direct:42"));
        assert!(sent[1].1.contains("sessionId: session-1"));
        assert!(sent[2].1.contains("Lifecycle: active"));
        assert!(sent[3].1.contains("session-1 -> fork-1"));
        assert!(sent[5].1.contains("Cleared session fork-1"));

        let prompts = test.session_host.submitted_prompts.lock().unwrap().clone();
        assert_eq!(
            prompts,
            vec![
                ("session-1".to_owned(), "hello".to_owned()),
                ("fork-1".to_owned(), "after fork".to_owned()),
                ("session-2".to_owned(), "fresh".to_owned()),
            ]
        );
        assert_eq!(
            *test.session_host.root_disposes.lock().unwrap(),
            vec!["fork-1".to_owned()]
        );
    }

    #[tokio::test]
    async fn chat_access_policy_is_explicit() {
        let cases: [(&str, &[&str], bool, &str, bool); 3] = [
            ("unlisted chat", &["42"], false, "99", false),
            ("empty allowlist", &[], false, "42", false),
            ("allow all", &[], true, "42", true),
        ];

        for (name, allowed_chat_ids, allow_all_chats, chat_id, allowed) in cases {
            let test = TestHarness::new(allowed_chat_ids, allow_all_chats);

            test.handle(chat_id, "request").await;

            assert_eq!(test.root_create_count(), usize::from(allowed), "{name}");
            assert_eq!(
                test.submitted_prompts().len(),
                usize::from(allowed),
                "{name}"
            );
            assert_eq!(test.sent_messages().len(), usize::from(allowed), "{name}");
        }
    }

    #[test]
    fn qq_access_policy_and_group_mention_wake_rules() {
        let cfg = QqChannelConfig {
            allowed_user_ids: vec!["1001".into()],
            allowed_group_ids: vec!["9001".into()],
            allowed_origins: vec!["qq:default:group:9002".into()],
            group_require_mention: true,
            wake_prefixes: vec!["!ai".into()],
            ..Default::default()
        };
        let policy = AccessPolicy::from_qq(&cfg);

        let allowed_dm = InboundEnvelope {
            origin: ChannelOrigin::new(ChannelPlatform::Qq, "default", ChatKind::Direct, "1001"),
            account_scope: "qq:default:2000".into(),
            sender_id: "1001".into(),
            message_id: Some("1".into()),
            self_id: Some("2000".into()),
            mentioned_bot: false,
            text: "hi".into(),
        };
        assert!(policy.authorize(&allowed_dm));
        assert_eq!(
            policy.extract_awake_text(&allowed_dm).as_deref(),
            Some("hi")
        );

        let unauthorized_dm = InboundEnvelope {
            origin: ChannelOrigin::new(ChannelPlatform::Qq, "default", ChatKind::Direct, "9999"),
            sender_id: "9999".into(),
            ..allowed_dm.clone()
        };
        assert!(!policy.authorize(&unauthorized_dm));

        let group_unmentioned = InboundEnvelope {
            origin: ChannelOrigin::new(ChannelPlatform::Qq, "default", ChatKind::Group, "9001"),
            mentioned_bot: false,
            text: "chatting".into(),
            ..allowed_dm.clone()
        };
        assert!(policy.authorize(&group_unmentioned));
        assert_eq!(policy.extract_awake_text(&group_unmentioned), None);

        let group_prefix = InboundEnvelope {
            text: "!ai explain rust".into(),
            ..group_unmentioned.clone()
        };
        assert_eq!(
            policy.extract_awake_text(&group_prefix).as_deref(),
            Some("explain rust")
        );

        let group_umo_mentioned = InboundEnvelope {
            origin: ChannelOrigin::new(ChannelPlatform::Qq, "default", ChatKind::Group, "9002"),
            mentioned_bot: true,
            text: "status please".into(),
            ..allowed_dm
        };
        assert!(policy.authorize(&group_umo_mentioned));
        assert_eq!(
            policy.extract_awake_text(&group_umo_mentioned).as_deref(),
            Some("status please")
        );
    }

    struct DelayAwareSink {
        replies: Mutex<Vec<(String, String)>>,
    }

    #[async_trait::async_trait]
    impl ChannelSink for DelayAwareSink {
        fn max_reply_chars(&self) -> usize {
            500
        }

        async fn send_reply(
            &self,
            target: &ReplyTarget,
            text: &str,
            _chunk_index: usize,
        ) -> Result<Option<String>, ExtensionError> {
            let mut replies = self.replies.lock().unwrap();
            replies.push((target.origin.umo(), text.to_owned()));
            Ok(Some(format!("delay-out-{}", replies.len())))
        }
    }

    #[tokio::test]
    async fn router_serializes_same_origin_and_runs_distinct_origins_concurrently() {
        let harness = TestHarness::new(&[], true);
        *harness.session_host.turn_delay_ms.lock().unwrap() = 80;

        let tasks = extension_tasks("channels-test");
        let sink = Arc::new(DelayAwareSink {
            replies: Mutex::new(Vec::new()),
        });
        let sink_dyn: Arc<dyn ChannelSink> = sink.clone();
        let policy = AccessPolicy::from_qq(&QqChannelConfig {
            allow_all_private: true,
            ..Default::default()
        });

        let mk_env = |chat_id: &str, text: &str| InboundEnvelope {
            origin: ChannelOrigin::new(ChannelPlatform::Qq, "default", ChatKind::Direct, chat_id),
            account_scope: "qq:default:2000".into(),
            sender_id: chat_id.to_owned(),
            message_id: None,
            self_id: Some("2000".into()),
            mentioned_bot: false,
            text: text.to_owned(),
        };

        harness.router.dispatch_background(
            &tasks,
            policy.clone(),
            Arc::clone(&sink_dyn),
            mk_env("101", "a1"),
        );
        harness.router.dispatch_background(
            &tasks,
            policy.clone(),
            Arc::clone(&sink_dyn),
            mk_env("101", "a2"),
        );
        harness.router.dispatch_background(
            &tasks,
            policy,
            Arc::clone(&sink_dyn),
            mk_env("202", "b1"),
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while sink.replies.lock().unwrap().len() < 3 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for background channel tasks"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        assert!(
            harness
                .session_host
                .max_concurrent_turns
                .load(Ordering::SeqCst)
                >= 2,
            "distinct origins should run concurrently"
        );
        let origin_101_replies: Vec<String> = sink
            .replies
            .lock()
            .unwrap()
            .iter()
            .filter(|(umo, _)| umo == "qq:default:direct:101")
            .map(|(_, text)| text.clone())
            .collect();
        assert_eq!(origin_101_replies, vec!["reply: a1", "reply: a2"]);
    }

    #[test]
    fn onebot_decodes_array_cq_mentions_and_filters_self_and_butler() {
        let array_frame = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 20000,
            "group_id": 88888,
            "user_id": 12345,
            "message_id": 77,
            "message": [
                { "type": "at", "data": { "qq": "20000" } },
                { "type": "text", "data": { "text": "  hello\nworld" } }
            ]
        })
        .to_string();
        let OneBotFrame::Message(event) = parse_frame(&array_frame).unwrap() else {
            panic!("expected message frame");
        };
        let inbound = decode_inbound(event, "default").unwrap();
        assert_eq!(inbound.origin.umo(), "qq:default:group:88888");
        assert_eq!(inbound.sender_id, "12345");
        assert_eq!(inbound.message_id.as_deref(), Some("77"));
        assert!(inbound.mentioned_bot);
        assert_eq!(inbound.text, "hello\nworld");

        let cq_frame = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": "20000",
            "group_id": "88888",
            "user_id": "12345",
            "message_id": "78",
            "message": "[CQ:at,qq=20000] &#91;check&#93; &amp; fix[CQ:image,file=a.png]"
        })
        .to_string();
        let OneBotFrame::Message(cq_event) = parse_frame(&cq_frame).unwrap() else {
            panic!("expected cq message frame");
        };
        let cq_inbound = decode_inbound(cq_event, "default").unwrap();
        assert!(cq_inbound.mentioned_bot);
        assert_eq!(cq_inbound.text, "[check] & fix");

        let all_only_frame = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 20000,
            "group_id": 88888,
            "user_id": 12345,
            "message": [
                { "type": "at", "data": { "qq": "all" } },
                { "type": "text", "data": { "text": " notice" } }
            ]
        })
        .to_string();
        let OneBotFrame::Message(all_event) = parse_frame(&all_only_frame).unwrap() else {
            panic!("expected all event");
        };
        let all_inbound = decode_inbound(all_event, "default").unwrap();
        assert!(!all_inbound.mentioned_bot);

        for ignored_user in ["20000", "2854196310"] {
            let ignored = json!({
                "post_type": "message",
                "message_type": "private",
                "self_id": 20000,
                "user_id": ignored_user,
                "message": [{ "type": "text", "data": { "text": "hi" } }]
            })
            .to_string();
            let OneBotFrame::Message(ev) = parse_frame(&ignored).unwrap() else {
                panic!("expected event");
            };
            assert!(decode_inbound(ev, "default").is_none());
        }
    }

    #[test]
    fn onebot_builds_private_and_group_outbound_actions() {
        let cfg = QqChannelConfig::default();
        let group_target = ReplyTarget {
            origin: ChannelOrigin::new(ChannelPlatform::Qq, "default", ChatKind::Group, "88888"),
            reply_to_message_id: Some("77".into()),
            sender_id: Some("12345".into()),
            self_id: Some("20000".into()),
        };
        let first_chunk = build_send_action(&group_target, "hello", 0, &cfg, "echo-1").unwrap();
        assert_eq!(first_chunk["action"], "send_group_msg");
        assert_eq!(first_chunk["params"]["group_id"], 88888);
        assert_eq!(first_chunk["params"]["message"][0]["type"], "reply");
        assert_eq!(first_chunk["params"]["message"][1]["type"], "at");
        assert_eq!(first_chunk["params"]["message"][3]["data"]["text"], "hello");

        let second_chunk = build_send_action(&group_target, "part2", 1, &cfg, "echo-2").unwrap();
        assert_eq!(
            second_chunk["params"]["message"].as_array().unwrap().len(),
            1
        );

        let dm_target = ReplyTarget {
            origin: ChannelOrigin::new(ChannelPlatform::Qq, "default", ChatKind::Direct, "12345"),
            reply_to_message_id: Some("55".into()),
            sender_id: Some("12345".into()),
            self_id: Some("20000".into()),
        };
        let dm_action = build_send_action(&dm_target, "hi", 0, &cfg, "echo-3").unwrap();
        assert_eq!(dm_action["action"], "send_private_msg");
        assert_eq!(dm_action["params"]["user_id"], 12345);
        assert_eq!(dm_action["params"]["message"][0]["type"], "reply");
        assert_eq!(dm_action["params"]["message"][1]["data"]["text"], "hi");
    }

    #[tokio::test]
    async fn qq_reverse_ws_enforces_path_and_auth_and_round_trips_group_message() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let harness = TestHarness::new(&[], true);
        let cfg = QqChannelConfig {
            enabled: true,
            ws_path: "/onebot/ws".into(),
            access_token: Some("secret-token".into()),
            allow_all_groups: true,
            chunk_delay_ms: 0,
            ..Default::default()
        };
        let tasks = extension_tasks("qq-reverse-test");
        let shutdown = tasks.cancellation();
        let hub = Arc::new(OneBotConnectionHub::default());
        let sink: Arc<dyn ChannelSink> =
            Arc::new(QqSink::new(Arc::clone(&hub), cfg.clone(), shutdown.clone()));
        let ctx = QqDispatchContext {
            cfg: cfg.clone(),
            hub,
            router: Arc::clone(&harness.router),
            policy: AccessPolicy::from_qq(&cfg),
            sink,
            status: Arc::new(ChannelStatusTracker::default()),
            tasks: tasks.clone(),
        };

        let server_shutdown = shutdown.clone();
        tasks.spawn("qq-reverse-server", async move {
            run_reverse_ws_with_listener(
                listener,
                ctx,
                Some("secret-token".into()),
                server_shutdown,
            )
            .await;
        });

        let wrong_path_uri: Uri = format!("ws://{addr}/wrong?access_token=secret-token")
            .parse()
            .unwrap();
        assert!(connect_async(wrong_path_uri).await.is_err());

        let bad_token_uri: Uri = format!("ws://{addr}/onebot/ws?access_token=nope")
            .parse()
            .unwrap();
        assert!(connect_async(bad_token_uri).await.is_err());

        let bearer_uri: Uri = format!("ws://{addr}/onebot/ws").parse().unwrap();
        let bearer_req = ClientRequestBuilder::new(bearer_uri)
            .with_header("Authorization", "Bearer secret-token");
        let (mut bearer_ws, _) = connect_async(bearer_req).await.unwrap();
        let _ = bearer_ws.close(None).await;

        let ok_uri: Uri = format!("ws://{addr}/onebot/ws?access_token=secret-token")
            .parse()
            .unwrap();
        let (mut ws, _) = connect_async(ok_uri).await.unwrap();

        ws.send(Message::text(
            json!({
                "post_type": "message",
                "message_type": "group",
                "self_id": 20000,
                "group_id": 88888,
                "user_id": 12345,
                "message_id": 77,
                "message": [
                    { "type": "at", "data": { "qq": "20000" } },
                    { "type": "text", "data": { "text": " ping qq" } }
                ]
            })
            .to_string(),
        ))
        .await
        .unwrap();

        let outbound = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let Message::Text(outbound_text) = outbound else {
            panic!("expected text frame from reverse ws server");
        };
        let action: Value = serde_json::from_str(outbound_text.as_str()).unwrap();
        assert_eq!(action["action"], "send_group_msg");
        assert_eq!(action["params"]["group_id"], 88888);
        assert_eq!(
            action["params"]["message"][3]["data"]["text"],
            "reply: ping qq"
        );
        let echo = action["echo"].as_str().unwrap().to_owned();

        ws.send(Message::text(
            json!({
                "status": "ok",
                "retcode": 0,
                "data": { "message_id": 500 },
                "echo": echo
            })
            .to_string(),
        ))
        .await
        .unwrap();

        shutdown.cancel();
        let _ = ws.close(None).await;
    }

    #[tokio::test]
    async fn qq_forward_ws_connects_with_bearer_header_and_round_trips_private_message() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let harness = TestHarness::new(&[], true);
        let cfg = QqChannelConfig {
            enabled: true,
            mode: QqTransportMode::ForwardWs,
            ws_url: Some(format!("ws://{addr}/")),
            access_token: Some("fwd-secret".into()),
            allow_all_private: true,
            chunk_delay_ms: 0,
            ..Default::default()
        };
        let tasks = extension_tasks("qq-forward-test");
        let shutdown = tasks.cancellation();
        let hub = Arc::new(OneBotConnectionHub::default());
        let sink: Arc<dyn ChannelSink> =
            Arc::new(QqSink::new(Arc::clone(&hub), cfg.clone(), shutdown.clone()));
        let ctx = QqDispatchContext {
            cfg: cfg.clone(),
            hub,
            router: Arc::clone(&harness.router),
            policy: AccessPolicy::from_qq(&cfg),
            sink,
            status: Arc::new(ChannelStatusTracker::default()),
            tasks: tasks.clone(),
        };

        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            // tungstenite's `Callback` trait mandates unboxed `ErrorResponse` (136 bytes).
            #[allow(clippy::result_large_err)]
            let ws_stream = accept_hdr_async(
                stream,
                |req: &Request, res: Response| -> Result<Response, ErrorResponse> {
                    let auth = req
                        .headers()
                        .get("Authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert_eq!(auth, "Bearer fwd-secret");
                    Ok(res)
                },
            )
            .await
            .unwrap();
            let (mut write, mut read) = ws_stream.split();

            write
                .send(Message::text(
                    json!({
                        "post_type": "message",
                        "message_type": "private",
                        "self_id": 20000,
                        "user_id": 54321,
                        "message_id": 11,
                        "message": "hello forward"
                    })
                    .to_string(),
                ))
                .await
                .unwrap();

            let msg = tokio::time::timeout(Duration::from_secs(5), read.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let Message::Text(text) = msg else {
                panic!("expected text frame");
            };
            let action: Value = serde_json::from_str(text.as_str()).unwrap();
            assert_eq!(action["action"], "send_private_msg");
            assert_eq!(action["params"]["user_id"], 54321);
            assert_eq!(
                action["params"]["message"][1]["data"]["text"],
                "reply: hello forward"
            );
            let echo = action["echo"].as_str().unwrap().to_owned();

            write
                .send(Message::text(
                    json!({
                        "status": "ok",
                        "retcode": 0,
                        "echo": echo
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
        });

        let ws_url = cfg.ws_url.clone().unwrap();
        let client_shutdown = shutdown.clone();
        let client_handle = tokio::spawn(async move {
            let _ = run_forward_ws_once(&ctx, &ws_url, Some("fwd-secret"), &client_shutdown).await;
        });

        server_task.await.unwrap();
        shutdown.cancel();
        let _ = client_handle.await;
    }

    #[derive(Default)]
    struct FakeQqOfficialApi {
        sent: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait::async_trait]
    impl QqOfficialApi for FakeQqOfficialApi {
        async fn access_token(&self) -> Result<String, QqOfficialError> {
            Ok("tok-official-test".to_owned())
        }

        async fn invalidate_token(&self, _rejected_token: Option<&str>) {}

        async fn get_gateway_url(&self) -> Result<String, QqOfficialError> {
            Ok("wss://example.test/gateway".to_owned())
        }

        async fn send_message(
            &self,
            path: &str,
            body: &Value,
        ) -> Result<Option<String>, QqOfficialError> {
            let mut sent = self.sent.lock().unwrap();
            sent.push((path.to_owned(), body.clone()));
            Ok(Some(format!("qq-official-out-{}", sent.len())))
        }
    }

    #[test]
    fn qq_official_config_deserializes_and_validates_modes() {
        let defaults = load_and_validate_config(&extension_config("test", json!({}))).unwrap();
        assert!(!defaults.qq_official.enabled);
        assert_eq!(defaults.qq_official.mode, QqOfficialTransportMode::Webhook);
        assert_eq!(defaults.qq_official.listen_host, "127.0.0.1");
        assert_eq!(defaults.qq_official.listen_port, 6196);
        assert_eq!(defaults.qq_official.webhook_path, "/qq/webhook");
        assert!(defaults.qq_official.enable_group_c2c);
        assert!(defaults.qq_official.enable_public_guild);
        assert!(!defaults.qq_official.enable_private_guild);
        assert!(!defaults.qq_official.enable_guild_dm);
        assert_eq!(defaults.qq_official.max_reply_chars, 2000);
        assert_eq!(
            defaults.qq_official.intents_bitmask(),
            (1 << 25) | (1 << 30)
        );

        let ws_cfg = load_and_validate_config(&extension_config(
            "test",
            json!({
                "qqOfficial": {
                    "enabled": true,
                    "mode": "websocket",
                    "appId": "102000001",
                    "clientSecretEnv": "QQ_OFFICIAL_SECRET",
                    "sandbox": true,
                    "enableGroupC2c": true,
                    "enablePublicGuild": true,
                    "enablePrivateGuild": true,
                    "enableGuildDm": true,
                    "allowedChannelIds": ["chan-1"]
                }
            }),
        ))
        .unwrap();
        assert!(ws_cfg.qq_official.enabled);
        assert_eq!(ws_cfg.qq_official.mode, QqOfficialTransportMode::Websocket);
        assert!(ws_cfg.qq_official.sandbox);
        assert_eq!(
            ws_cfg.qq_official.intents_bitmask(),
            (1 << 25) | (1 << 30) | (1 << 9) | (1 << 12)
        );
        assert_eq!(ws_cfg.qq_official.allowed_channel_ids, vec!["chan-1"]);

        for invalid in [
            json!({ "qqOfficial": { "enabled": true, "clientSecret": "sec" } }),
            json!({ "qqOfficial": { "enabled": true, "appId": "102", "clientSecret": "env:   " } }),
            json!({ "qqOfficial": { "enabled": true, "appId": "102", "clientSecret": "sec", "mode": "webhook", "listenPort": 0 } }),
            json!({ "qqOfficial": { "enabled": true, "appId": "102", "clientSecret": "sec", "mode": "websocket", "enableGroupC2c": false, "enablePublicGuild": false } }),
            json!({ "qqOfficial": { "webhookPath": "qq/webhook" } }),
            json!({ "qqOfficial": { "maxReplyChars": 0 } }),
            json!({ "qqOfficial": { "instanceId": "bad/id" } }),
        ] {
            assert!(
                load_and_validate_config(&extension_config("test", invalid.clone())).is_err(),
                "expected invalid qqOfficial config to be rejected: {invalid}"
            );
        }
    }

    #[test]
    fn qq_official_decodes_c2c_group_guild_and_dm_events() {
        let c2c = decode_dispatch_event(
            "C2C_MESSAGE_CREATE",
            &json!({
                "id": "msg-c2c-1",
                "content": " hello c2c ",
                "author": { "user_openid": "user-open-1" }
            }),
            "default",
            "102001",
            None,
        )
        .unwrap();
        assert_eq!(c2c.origin.umo(), "qq_official:default:direct:user-open-1");
        assert_eq!(c2c.sender_id, "user-open-1");
        assert_eq!(c2c.text, "hello c2c");
        assert!(!c2c.mentioned_bot);

        let group_at = decode_dispatch_event(
            "GROUP_AT_MESSAGE_CREATE",
            &json!({
                "id": "msg-grp-1",
                "group_openid": "grp-open-1",
                "content": "<qqbot-at-user id=\"bot-99\" />  check Cargo.toml",
                "mentions": [{ "id": "bot-99", "is_you": true }],
                "author": { "member_openid": "mem-open-1" }
            }),
            "default",
            "102001",
            None,
        )
        .unwrap();
        assert_eq!(
            group_at.origin.umo(),
            "qq_official:default:group:grp-open-1"
        );
        assert_eq!(group_at.sender_id, "mem-open-1");
        assert!(group_at.mentioned_bot);
        assert_eq!(group_at.text, "check Cargo.toml");

        let group_plain = decode_dispatch_event(
            "GROUP_MESSAGE_CREATE",
            &json!({
                "id": "msg-grp-2",
                "group_openid": "grp-open-1",
                "content": "random chatter",
                "author": { "member_openid": "mem-open-1" }
            }),
            "default",
            "102001",
            Some("bot-99"),
        )
        .unwrap();
        assert!(!group_plain.mentioned_bot);

        let guild = decode_dispatch_event(
            "AT_MESSAGE_CREATE",
            &json!({
                "id": "msg-ch-1",
                "channel_id": "chan-7",
                "content": "<@!bot-guild> /status",
                "mentions": [{ "id": "bot-guild", "bot": true }],
                "author": { "id": "u-7", "bot": false }
            }),
            "default",
            "102001",
            Some("bot-guild"),
        )
        .unwrap();
        assert_eq!(guild.origin.umo(), "qq_official:default:channel:chan-7");
        assert!(guild.mentioned_bot);
        assert_eq!(guild.text, "/status");

        assert!(
            decode_dispatch_event(
                "AT_MESSAGE_CREATE",
                &json!({
                    "id": "msg-bot-echo",
                    "channel_id": "chan-7",
                    "content": "self",
                    "author": { "id": "bot-guild", "bot": true }
                }),
                "default",
                "102001",
                Some("bot-guild"),
            )
            .is_none()
        );

        let guild_dm = decode_dispatch_event(
            "DIRECT_MESSAGE_CREATE",
            &json!({
                "id": "msg-dm-1",
                "guild_id": "dm-guild-3",
                "content": "dm question",
                "author": { "id": "u-8", "bot": false }
            }),
            "default",
            "102001",
            None,
        )
        .unwrap();
        assert_eq!(
            guild_dm.origin.umo(),
            "qq_official:default:guild_dm:dm-guild-3"
        );
        assert!(!guild_dm.mentioned_bot);

        let policy = AccessPolicy::from_qq_official(&QqOfficialChannelConfig {
            allowed_user_ids: vec!["u-8".into()],
            allowed_channel_ids: vec!["chan-7".into()],
            ..Default::default()
        });
        assert!(!policy.authorize(&c2c));
        assert!(policy.authorize(&guild));
        assert!(policy.authorize(&guild_dm));
    }

    #[test]
    fn qq_official_builds_outbound_requests_for_all_four_scenes() {
        let mk_target = |kind: ChatKind, chat_id: &str| ReplyTarget {
            origin: ChannelOrigin::new(ChannelPlatform::QqOfficial, "default", kind, chat_id),
            reply_to_message_id: Some("orig-msg-1".into()),
            sender_id: Some("sender-1".into()),
            self_id: None,
        };

        let (dm_path, dm_body) =
            build_send_request(&mk_target(ChatKind::Direct, "user-open-1"), "hi", 0).unwrap();
        assert_eq!(dm_path, "/v2/users/user-open-1/messages");
        assert_eq!(dm_body["msg_type"], 0);
        assert_eq!(dm_body["msg_seq"], 1);
        assert_eq!(dm_body["msg_id"], "orig-msg-1");
        assert_eq!(dm_body["content"], "hi");

        let (grp_path, grp_body) =
            build_send_request(&mk_target(ChatKind::Group, "grp-open-2"), "part3", 2).unwrap();
        assert_eq!(grp_path, "/v2/groups/grp-open-2/messages");
        assert_eq!(grp_body["msg_type"], 0);
        assert_eq!(grp_body["msg_seq"], 3);

        let (chan_path, chan_body) =
            build_send_request(&mk_target(ChatKind::GuildChannel, "chan-3"), "ch reply", 0)
                .unwrap();
        assert_eq!(chan_path, "/channels/chan-3/messages");
        assert_eq!(chan_body["content"], "ch reply");
        assert_eq!(chan_body["msg_id"], "orig-msg-1");
        assert!(chan_body.get("msg_type").is_none());

        let (guild_dm_path, guild_dm_body) =
            build_send_request(&mk_target(ChatKind::GuildDirect, "dm-4"), "dm reply", 0).unwrap();
        assert_eq!(guild_dm_path, "/dms/dm-4/messages");
        assert_eq!(guild_dm_body["content"], "dm reply");

        for bad_id in ["", "../evil", "a/b", "has space"] {
            assert!(
                build_send_request(&mk_target(ChatKind::Direct, bad_id), "hi", 0).is_err(),
                "expected invalid target rejection for `{bad_id}`"
            );
        }
    }

    #[tokio::test]
    async fn qq_official_webhook_end_to_end_validation_signature_dedup_and_reply() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let harness = TestHarness::new(&[], true);
        let secret = "official-webhook-secret-key";
        let cfg = QqOfficialChannelConfig {
            enabled: true,
            app_id: Some("102000001".into()),
            client_secret: Some(secret.into()),
            webhook_path: "/qq/webhook".into(),
            allow_all_groups: true,
            chunk_delay_ms: 0,
            ..Default::default()
        };
        let tasks = extension_tasks("qq-official-webhook-test");
        let shutdown = tasks.cancellation();
        let fake_api = Arc::new(FakeQqOfficialApi::default());
        let api_dyn: Arc<dyn QqOfficialApi> = fake_api.clone();
        let sink: Arc<dyn ChannelSink> =
            Arc::new(QqOfficialSink::new(api_dyn.clone(), cfg.clone()));
        let ctx = QqOfficialDispatchContext {
            cfg: cfg.clone(),
            app_id: "102000001".into(),
            client_secret: secret.into(),
            api: api_dyn,
            router: Arc::clone(&harness.router),
            policy: AccessPolicy::from_qq_official(&cfg),
            sink,
            status: Arc::new(ChannelStatusTracker::default()),
            tasks: tasks.clone(),
            bot_id: Arc::new(ParkingMutex::new(None)),
        };

        let server_shutdown = shutdown.clone();
        tasks.spawn("qq-official-webhook-server", async move {
            let _ = run_webhook_with_listener(listener, ctx, server_shutdown).await;
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/qq/webhook");
        let now_ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .to_string();

        // op=13 must reject forged JSON payloads (Ed25519 signing oracle regression).
        let oracle_resp = client
            .post(&url)
            .json(&json!({
                "op": 13,
                "d": {
                    "plain_token": r#"{"op":0,"t":"C2C_MESSAGE_CREATE","d":{}}"#,
                    "event_ts": now_ts
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(oracle_resp.status(), 400);

        // op=13 must reject non-numeric and stale event_ts values.
        let bad_ts_resp = client
            .post(&url)
            .json(&json!({
                "op": 13,
                "d": { "plain_token": "tok-123", "event_ts": "not-numeric" }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_ts_resp.status(), 400);

        let stale_val_resp = client
            .post(&url)
            .json(&json!({
                "op": 13,
                "d": { "plain_token": "tok-123", "event_ts": "1700000001" }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(stale_val_resp.status(), 400);

        let val_resp = client
            .post(&url)
            .json(&json!({
                "op": 13,
                "d": { "plain_token": "tok-123", "event_ts": now_ts }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(val_resp.status(), 200);
        let val_json: Value = val_resp.json().await.unwrap();
        assert_eq!(val_json["plain_token"], "tok-123");
        let sig_hex = val_json["signature"].as_str().unwrap();
        assert!(verify_webhook_signature(
            secret,
            Some(&now_ts),
            Some(sig_hex),
            b"tok-123"
        ));

        let bad_sig_resp = client
            .post(&url)
            .header("X-Signature-Timestamp", &now_ts)
            .header("X-Signature-Ed25519", "00".repeat(64))
            .body(r#"{"op":0,"t":"C2C_MESSAGE_CREATE","id":"bad-1","d":{}}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(bad_sig_resp.status(), 401);

        let event_body = json!({
            "op": 0,
            "id": "evt-dedup-1",
            "t": "GROUP_AT_MESSAGE_CREATE",
            "d": {
                "id": "msg-1",
                "group_openid": "group-open-1",
                "content": "<qqbot-at-user id=\"bot-1\" /> ping official",
                "mentions": [{ "id": "bot-1", "is_you": true }],
                "author": { "member_openid": "member-1" }
            }
        })
        .to_string();

        // op=0 must reject stale timestamps even with a cryptographically valid Ed25519 signature.
        let stale_ts = "1700000003";
        let stale_sig =
            sign_webhook_payload_for_test(secret, stale_ts, event_body.as_bytes()).unwrap();
        let stale_event_resp = client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("X-Signature-Timestamp", stale_ts)
            .header("X-Signature-Ed25519", &stale_sig)
            .body(event_body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(stale_event_resp.status(), 401);

        // Oversized webhook body must be rejected before JSON parsing.
        let oversized_resp = client
            .post(&url)
            .header("Content-Type", "application/json")
            .body(vec![b' '; 300 * 1024])
            .send()
            .await
            .unwrap();
        assert_eq!(oversized_resp.status(), 413);

        let sig = sign_webhook_payload_for_test(secret, &now_ts, event_body.as_bytes()).unwrap();

        for _ in 0..2 {
            let resp = client
                .post(&url)
                .header("Content-Type", "application/json")
                .header("X-Signature-Timestamp", &now_ts)
                .header("X-Signature-Ed25519", &sig)
                .body(event_body.clone())
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            let ack: Value = resp.json().await.unwrap();
            assert_eq!(ack["opcode"], 12);
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while fake_api.sent.lock().unwrap().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for webhook outbound reply"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        let sent = fake_api.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "duplicate webhook event must run only once");
        assert_eq!(sent[0].0, "/v2/groups/group-open-1/messages");
        assert_eq!(sent[0].1["content"], "reply: ping official");
        assert_eq!(sent[0].1["msg_id"], "msg-1");
        assert_eq!(sent[0].1["msg_seq"], 1);
        assert_eq!(sent[0].1["msg_type"], 0);

        shutdown.cancel();
    }

    #[tokio::test]
    async fn qq_official_websocket_gateway_end_to_end_identify_dispatch_and_reply() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let harness = TestHarness::new(&[], true);
        let cfg = QqOfficialChannelConfig {
            enabled: true,
            mode: QqOfficialTransportMode::Websocket,
            app_id: Some("102000002".into()),
            client_secret: Some("ws-secret".into()),
            allow_all_private: true,
            chunk_delay_ms: 0,
            ..Default::default()
        };
        let tasks = extension_tasks("qq-official-ws-test");
        let shutdown = tasks.cancellation();
        let fake_api = Arc::new(FakeQqOfficialApi::default());
        let api_dyn: Arc<dyn QqOfficialApi> = fake_api.clone();
        let sink: Arc<dyn ChannelSink> =
            Arc::new(QqOfficialSink::new(api_dyn.clone(), cfg.clone()));
        let ctx = QqOfficialDispatchContext {
            cfg: cfg.clone(),
            app_id: "102000002".into(),
            client_secret: "ws-secret".into(),
            api: api_dyn,
            router: Arc::clone(&harness.router),
            policy: AccessPolicy::from_qq_official(&cfg),
            sink,
            status: Arc::new(ChannelStatusTracker::default()),
            tasks: tasks.clone(),
            bot_id: Arc::new(ParkingMutex::new(None)),
        };

        let expected_intents = cfg.intents_bitmask();
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

            ws.send(Message::text(
                json!({ "op": 10, "d": { "heartbeat_interval": 30000 } }).to_string(),
            ))
            .await
            .unwrap();

            let identify_msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let Message::Text(identify_text) = identify_msg else {
                panic!("expected identify text frame");
            };
            let identify: Value = serde_json::from_str(identify_text.as_str()).unwrap();
            assert_eq!(identify["op"], 2);
            assert_eq!(identify["d"]["token"], "QQBot tok-official-test");
            assert_eq!(identify["d"]["intents"], expected_intents);

            ws.send(Message::text(
                json!({
                    "op": 0,
                    "s": 1,
                    "t": "READY",
                    "d": {
                        "session_id": "sess-ws-1",
                        "user": { "id": "bot-uid-1" }
                    }
                })
                .to_string(),
            ))
            .await
            .unwrap();

            ws.send(Message::text(
                json!({
                    "op": 0,
                    "s": 2,
                    "t": "C2C_MESSAGE_CREATE",
                    "d": {
                        "id": "msg-ws-1",
                        "content": "hello ws",
                        "author": { "user_openid": "user-open-7" }
                    }
                })
                .to_string(),
            ))
            .await
            .unwrap();

            let _ = ws.next().await;
        });

        let ws_url = format!("ws://{addr}/");
        let client_ctx = ctx.clone();
        let client_shutdown = shutdown.clone();
        let client_task = tokio::spawn(async move {
            let mut resume = GatewayResumeState::default();
            let res = run_websocket_once(&client_ctx, &ws_url, &mut resume, &client_shutdown).await;
            (res, resume)
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while fake_api.sent.lock().unwrap().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for gateway outbound reply"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        let sent = fake_api.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "/v2/users/user-open-7/messages");
        assert_eq!(sent[0].1["content"], "reply: hello ws");
        assert_eq!(sent[0].1["msg_id"], "msg-ws-1");

        shutdown.cancel();
        let (ws_result, resume) = client_task.await.unwrap();
        assert!(ws_result.is_ok(), "unexpected gateway error: {ws_result:?}");
        assert_eq!(resume.session_id.as_deref(), Some("sess-ws-1"));
        assert_eq!(resume.last_seq, Some(2));
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn qq_official_http_api_fetches_caches_and_refreshes_token_on_401() {
        #[derive(Default)]
        struct MockApiState {
            token_fetches: AtomicUsize,
            send_attempts: AtomicUsize,
        }

        let state = Arc::new(MockApiState::default());
        let app = axum::Router::new()
            .route(
                "/app/getAppAccessToken",
                axum::routing::post(
                    |axum::extract::State(st): axum::extract::State<Arc<MockApiState>>,
                     axum::Json(body): axum::Json<Value>| async move {
                        assert_eq!(body["appId"], "app-1");
                        assert_eq!(body["clientSecret"], "sec-1");
                        let n = st.token_fetches.fetch_add(1, Ordering::SeqCst) + 1;
                        axum::Json(json!({
                            "access_token": format!("tok-{n}"),
                            "expires_in": "7200"
                        }))
                    },
                ),
            )
            .route(
                "/v2/users/u1/messages",
                axum::routing::post(
                    |axum::extract::State(st): axum::extract::State<Arc<MockApiState>>,
                     headers: axum::http::HeaderMap| async move {
                        let auth = headers
                            .get("Authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        assert_eq!(
                            headers.get("X-Union-Appid").and_then(|v| v.to_str().ok()),
                            Some("app-1")
                        );
                        let attempt = st.send_attempts.fetch_add(1, Ordering::SeqCst) + 1;
                        if attempt == 1 {
                            assert_eq!(auth, "QQBot tok-1");
                            (
                                axum::http::StatusCode::UNAUTHORIZED,
                                axum::Json(json!({ "code": 401, "message": "expired" })),
                            )
                        } else {
                            assert_eq!(auth, "QQBot tok-2");
                            (
                                axum::http::StatusCode::OK,
                                axum::Json(json!({ "id": "sent-1" })),
                            )
                        }
                    },
                ),
            )
            .route(
                "/gateway/bot",
                axum::routing::get(|headers: axum::http::HeaderMap| async move {
                    assert_eq!(
                        headers.get("Authorization").and_then(|v| v.to_str().ok()),
                        Some("QQBot tok-2")
                    );
                    axum::Json(json!({ "url": "wss://mock.gateway.test/ws" }))
                }),
            )
            .with_state(Arc::clone(&state));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(server_shutdown.cancelled_owned())
                .await;
        });

        let api = HttpQqOfficialApi::with_endpoints(
            "app-1".into(),
            "sec-1".into(),
            format!("http://{addr}"),
            format!("http://{addr}/app/getAppAccessToken"),
            5,
        );

        api.send_message(
            "/v2/users/u1/messages",
            &json!({ "content": "hi", "msg_type": 0, "msg_seq": 1 }),
        )
        .await
        .unwrap();
        let gw_url = api.get_gateway_url().await.unwrap();
        assert_eq!(gw_url, "wss://mock.gateway.test/ws");
        assert_eq!(state.token_fetches.load(Ordering::SeqCst), 2);
        assert_eq!(state.send_attempts.load(Ordering::SeqCst), 2);

        shutdown.cancel();
        let _ = server.await;
    }

    #[test]
    fn channels_extension_registers_six_authenticated_routes_and_keeps_cli_admission() {
        let ext = extension();
        let manifest = ext.manifest();
        assert!(
            manifest
                .capabilities()
                .contains(&ExtensionCapability::AuthenticatedHttp)
        );
        assert!(manifest.required_transport_features().is_empty());

        let mut registrar = Registrar::default();
        ext.register(&mut registrar);
        let (_, registrations) = registrar
            .finish(manifest)
            .expect("channels HTTP route registrations should be valid");

        let mut routes: Vec<(ExtensionHttpMethod, String, bool)> = registrations
            .http_routes()
            .iter()
            .map(|entry| {
                (
                    entry.route.method,
                    entry.route.path.clone(),
                    entry.route.access
                        == astrcode_extension_sdk::extension::ExtensionHttpAccess::Authenticated,
                )
            })
            .collect();
        routes.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));

        assert_eq!(
            routes,
            vec![
                (ExtensionHttpMethod::Get, "/rejected".to_owned(), true),
                (ExtensionHttpMethod::Delete, "/rejected".to_owned(), true),
                (ExtensionHttpMethod::Get, "/sessions".to_owned(), true),
                (
                    ExtensionHttpMethod::Post,
                    "/sessions/unbind".to_owned(),
                    true
                ),
                (ExtensionHttpMethod::Get, "/status".to_owned(), true),
                (ExtensionHttpMethod::Post, "/test".to_owned(), true),
            ]
        );

        assert_eq!(
            registrations.workbench_views(),
            &[
                WorkbenchView::webview("channels", "消息平台", "/index.html")
                    .icon("radio")
                    .order(10)
            ]
        );
        let asset_paths: Vec<&str> = registrations
            .workbench_assets()
            .iter()
            .map(|asset| asset.path.as_str())
            .collect();
        assert_eq!(asset_paths, vec!["/index.html", "/app.js"]);
    }

    #[tokio::test]
    async fn http_api_exposes_status_rejected_sessions_unbind_and_qq_connections() {
        use astrcode_extension_sdk::{
            extension::{ExtensionHttpHandler, ExtensionHttpRequest},
            testing::HttpContextBuilder,
        };

        let temp_dir = tempfile::tempdir().unwrap();
        let session_host = Arc::new(FakeSessionHost::default());
        let host = extension_host(
            session_host.clone(),
            HostScope::new(
                [ExtensionCapability::InputDelivery],
                [
                    HostOperation::SessionRootCreate,
                    HostOperation::SessionRootSubmitTurn,
                    HostOperation::SessionRootState,
                    HostOperation::SessionRootDispose,
                    HostOperation::SessionRootFork,
                ],
                false,
                true,
            ),
        );
        let session_control = host.session_control().unwrap();

        let cfg = crate::config::ChannelsConfig {
            owner_identities: Vec::new(),
            telegram: TelegramChannelConfig {
                enabled: true,
                bot_token: Some("tg-secret".into()),
                allowed_chat_ids: vec!["chat-1".into()],
                ..Default::default()
            },
            qq: QqChannelConfig {
                enabled: true,
                ..Default::default()
            },
            qq_official: QqOfficialChannelConfig {
                enabled: true,
                ..Default::default()
            },
        };
        let status = Arc::new(ChannelStatusTracker::new(&cfg));
        status.set_state(
            ChannelPlatform::Telegram,
            crate::status::ChannelHealthStateDto::Polling,
        );
        status.set_telegram_metadata(Some("astr_bot".into()), true);
        status.set_state(
            ChannelPlatform::Qq,
            crate::status::ChannelHealthStateDto::Listening,
        );
        status.set_state(
            ChannelPlatform::QqOfficial,
            crate::status::ChannelHealthStateDto::Listening,
        );

        let qq_hub = Arc::new(OneBotConnectionHub::default());
        let (conn_id, _rx) = qq_hub.allocate_connection(Some("20000".into()));

        let sessions = SessionStore::load(Some(temp_dir.path())).unwrap();
        let message_store = Arc::new(ChannelMessageStore::open(Some(temp_dir.path())).unwrap());
        let router = Arc::new(ChannelRouter::with_status(
            sessions,
            message_store,
            session_control,
            Arc::clone(&status),
        ));

        let fake_tg = Arc::new(FakeTelegram::default());
        let tg_sink = TelegramSink::new(fake_tg, "tg-secret".into(), cfg.telegram.clone());
        let tg_policy = AccessPolicy::from_telegram(&cfg.telegram);
        let shutdown = CancellationToken::new();

        // Authorized message creates session-1 and increments inbound/outbound metrics.
        router
            .handle_inbound(
                &tg_policy,
                &tg_sink,
                InboundEnvelope {
                    origin: ChannelOrigin::new(
                        ChannelPlatform::Telegram,
                        "default",
                        ChatKind::Direct,
                        "chat-1",
                    ),
                    account_scope: "acct-tg-1".into(),
                    sender_id: "user-1".into(),
                    message_id: None,
                    self_id: None,
                    mentioned_bot: false,
                    text: "hello".into(),
                },
                &shutdown,
            )
            .await
            .unwrap();

        // Unauthorized messages populate rejected log with deduplication + newest-first order.
        for text in ["first blocked", "second blocked"] {
            router
                .handle_inbound(
                    &tg_policy,
                    &tg_sink,
                    InboundEnvelope {
                        origin: ChannelOrigin::new(
                            ChannelPlatform::Telegram,
                            "default",
                            ChatKind::Direct,
                            "stranger-1",
                        ),
                        account_scope: "acct-tg-1".into(),
                        sender_id: "stranger-1".into(),
                        message_id: None,
                        self_id: None,
                        mentioned_bot: false,
                        text: text.into(),
                    },
                    &shutdown,
                )
                .await
                .unwrap();
        }
        let official_policy = AccessPolicy::from_qq_official(&cfg.qq_official);
        let long_text = "x".repeat(100);
        router
            .handle_inbound(
                &official_policy,
                &tg_sink,
                InboundEnvelope {
                    origin: ChannelOrigin::new(
                        ChannelPlatform::QqOfficial,
                        "default",
                        ChatKind::Direct,
                        "open-user-9",
                    ),
                    account_scope: "acct-qq-official".into(),
                    sender_id: "open-user-9".into(),
                    message_id: None,
                    self_id: None,
                    mentioned_bot: false,
                    text: long_text,
                },
                &shutdown,
            )
            .await
            .unwrap();

        let runtime_slot = Arc::new(ParkingMutex::new(None));
        let handler = ChannelsHttpHandler::new(Arc::clone(&runtime_slot));

        // 503 when runtime is inactive.
        let ctx_unavailable = HttpContextBuilder::new(
            EXTENSION_ID,
            ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/status"),
            ExtensionHttpRequest::new(ExtensionHttpMethod::Get, "/status"),
        )
        .build();
        assert_eq!(handler.handle(ctx_unavailable).await.unwrap().status, 503);

        *runtime_slot.lock() = Some(Arc::new(ChannelsRuntime {
            config: cfg,
            router,
            status,
            qq_hub: Arc::clone(&qq_hub),
        }));

        let dispatch = |method: ExtensionHttpMethod, path: &str, body: Value| {
            let mut req = ExtensionHttpRequest::new(method, path);
            req.body = body;
            HttpContextBuilder::new(
                EXTENSION_ID,
                ExtensionHttpRoute::authenticated(method, path),
                req,
            )
            .build()
        };

        // GET /status
        let status_resp = handler
            .handle(dispatch(ExtensionHttpMethod::Get, "/status", Value::Null))
            .await
            .unwrap();
        assert_eq!(status_resp.status, 200);
        assert_eq!(status_resp.body["enabled"], true);
        assert_eq!(status_resp.body["activeSessionBindings"], 1);
        assert_eq!(status_resp.body["rejectedCount"], 2);
        assert_eq!(status_resp.body["telegram"]["state"], "polling");
        assert_eq!(status_resp.body["telegram"]["botUsername"], "astr_bot");
        assert_eq!(status_resp.body["telegram"]["inboundCount"], 1);
        assert_eq!(status_resp.body["telegram"]["outboundCount"], 1);
        assert_eq!(status_resp.body["telegram"]["rejectedCount"], 2);
        assert_eq!(status_resp.body["qq"]["state"], "connected");
        assert_eq!(status_resp.body["qq"]["activeConnections"], 1);
        assert_eq!(status_resp.body["qq"]["connectedSelfIds"], json!(["20000"]));
        assert_eq!(
            status_resp.body["qqOfficial"]["webhookEndpoint"],
            "http://127.0.0.1:6196/qq/webhook"
        );
        assert_eq!(status_resp.body["qqOfficial"]["rejectedCount"], 1);

        // GET /rejected
        let rejected_resp = handler
            .handle(dispatch(ExtensionHttpMethod::Get, "/rejected", Value::Null))
            .await
            .unwrap();
        assert_eq!(rejected_resp.status, 200);
        let rejected = rejected_resp.body["rejected"].as_array().unwrap();
        assert_eq!(rejected.len(), 2);
        assert_eq!(rejected[0]["umo"], "qq_official:default:direct:open-user-9");
        assert_eq!(rejected[0]["count"], 1);
        assert!(rejected[0]["preview"].as_str().unwrap().ends_with("..."));
        assert_eq!(rejected[1]["umo"], "telegram:default:direct:stranger-1");
        assert_eq!(rejected[1]["count"], 2);
        assert_eq!(rejected[1]["preview"], "second blocked");

        // DELETE /rejected
        let cleared_resp = handler
            .handle(dispatch(
                ExtensionHttpMethod::Delete,
                "/rejected",
                Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(cleared_resp.status, 200);
        assert_eq!(cleared_resp.body["cleared"], 2);

        let rejected_after = handler
            .handle(dispatch(ExtensionHttpMethod::Get, "/rejected", Value::Null))
            .await
            .unwrap();
        assert_eq!(rejected_after.body["rejected"], json!([]));

        // GET /sessions
        let sessions_resp = handler
            .handle(dispatch(ExtensionHttpMethod::Get, "/sessions", Value::Null))
            .await
            .unwrap();
        assert_eq!(sessions_resp.status, 200);
        let bindings = sessions_resp.body["sessions"].as_array().unwrap();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0]["accountScope"], "acct-tg-1");
        assert_eq!(bindings[0]["umo"], "telegram:default:direct:chat-1");
        assert_eq!(bindings[0]["sessionId"], "session-1");
        assert_eq!(bindings[0]["platform"], "telegram");
        assert_eq!(bindings[0]["instanceId"], "default");
        assert_eq!(bindings[0]["chatKind"], "direct");
        assert_eq!(bindings[0]["chatId"], "chat-1");

        // Invalid unbind (empty fields) -> 400
        let bad_unbind = handler
            .handle(dispatch(
                ExtensionHttpMethod::Post,
                "/sessions/unbind",
                json!({ "accountScope": " ", "umo": "" }),
            ))
            .await
            .unwrap();
        assert_eq!(bad_unbind.status, 400);

        // POST /sessions/unbind with disposeSession=true removes session and persists to disk.
        let unbind_resp = handler
            .handle(dispatch(
                ExtensionHttpMethod::Post,
                "/sessions/unbind",
                json!({
                    "accountScope": "acct-tg-1",
                    "umo": "telegram:default:direct:chat-1",
                    "disposeSession": true
                }),
            ))
            .await
            .unwrap();
        assert_eq!(unbind_resp.status, 200);
        assert_eq!(unbind_resp.body["removed"], true);
        assert_eq!(unbind_resp.body["sessionId"], "session-1");
        assert!(
            session_host
                .disposed_sessions
                .lock()
                .unwrap()
                .contains("session-1")
        );

        let sessions_after = handler
            .handle(dispatch(ExtensionHttpMethod::Get, "/sessions", Value::Null))
            .await
            .unwrap();
        assert_eq!(sessions_after.body["sessions"], json!([]));
        let reloaded = SessionStore::load(Some(temp_dir.path())).unwrap();
        assert_eq!(reloaded.len(), 0);

        qq_hub.unregister_connection(conn_id);
    }

    #[tokio::test]
    async fn http_api_test_probes_validate_credentials_and_scrub_secrets() {
        use astrcode_extension_sdk::{
            extension::{ExtensionHttpHandler, ExtensionHttpRequest},
            testing::HttpContextBuilder,
        };

        // 1. Mock Telegram & QQ Official API HTTP servers.
        let tg_app = axum::Router::new()
            .route(
                "/botsecret-tg-token/getMe",
                axum::routing::post(|| async {
                    axum::Json(json!({ "ok": true, "result": { "id": 1, "username": "probe_tg_bot" } }))
                }),
            )
            .route(
                "/botbad-secret-tok/getMe",
                axum::routing::post(|| async {
                    (
                        axum::http::StatusCode::UNAUTHORIZED,
                        axum::Json(json!({ "ok": false, "description": "Unauthorized for bad-secret-tok" })),
                    )
                }),
            );
        let tg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tg_addr = tg_listener.local_addr().unwrap();

        let qq_app = axum::Router::new()
            .route(
                "/app/getAppAccessToken",
                axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                    if body["clientSecret"] == "good-secret" {
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(json!({ "access_token": "tok-official-99", "expires_in": 7200 })),
                        )
                    } else {
                        (
                            axum::http::StatusCode::UNAUTHORIZED,
                            axum::Json(json!({ "message": format!("bad secret {}", body["clientSecret"]) })),
                        )
                    }
                }),
            )
            .route(
                "/gateway/bot",
                axum::routing::get(|| async { axum::Json(json!({ "url": "wss://mock.qq.test/ws" })) }),
            );
        let qq_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let qq_addr = qq_listener.local_addr().unwrap();

        // 2. Mock OneBot forwardWs server.
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();

        let shutdown = CancellationToken::new();
        let tg_shutdown = shutdown.clone();
        let qq_shutdown = shutdown.clone();
        let ws_shutdown = shutdown.clone();
        tokio::spawn(async move {
            let _ = axum::serve(tg_listener, tg_app)
                .with_graceful_shutdown(tg_shutdown.cancelled_owned())
                .await;
        });
        tokio::spawn(async move {
            let _ = axum::serve(qq_listener, qq_app)
                .with_graceful_shutdown(qq_shutdown.cancelled_owned())
                .await;
        });
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = ws_shutdown.cancelled() => return,
                    res = ws_listener.accept() => res,
                };
                let Ok((stream, _)) = accepted else {
                    return;
                };
                #[allow(clippy::result_large_err)]
                if let Ok(mut ws) = accept_hdr_async(
                    stream,
                    |req: &Request, res: Response| -> Result<Response, ErrorResponse> {
                        assert_eq!(
                            req.headers()
                                .get("Authorization")
                                .and_then(|v| v.to_str().ok()),
                            Some("Bearer fwd-probe-secret")
                        );
                        Ok(res)
                    },
                )
                .await
                {
                    let _ = ws.close(None).await;
                }
            }
        });

        let tg_api = HttpTelegramApi::with_base_url(format!("http://{tg_addr}"));
        let tg_ok = http_api::test_telegram_connection(&tg_api, "secret-tg-token", 5).await;
        assert!(tg_ok.ok);
        assert_eq!(tg_ok.details.unwrap()["botUsername"], "probe_tg_bot");

        let tg_err = http_api::test_telegram_connection(&tg_api, "bad-secret-tok", 5).await;
        assert!(!tg_err.ok);
        assert!(!tg_err.message.contains("bad-secret-tok"));
        assert!(tg_err.message.contains("***"));

        let official_ok_api = HttpQqOfficialApi::with_endpoints(
            "app-ok".into(),
            "good-secret".into(),
            format!("http://{qq_addr}"),
            format!("http://{qq_addr}/app/getAppAccessToken"),
            5,
        );
        let official_ws = http_api::test_qq_official_connection(
            &official_ok_api,
            Some("app-ok"),
            &["good-secret"],
            false,
            QqOfficialTransportMode::Websocket,
        )
        .await;
        assert!(official_ws.ok);
        assert_eq!(
            official_ws.details.as_ref().unwrap()["gatewayUrl"],
            "wss://mock.qq.test/ws"
        );
        let serialized_official = serde_json::to_string(&official_ws).unwrap();
        assert!(!serialized_official.contains("good-secret"));
        assert!(!serialized_official.contains("tok-official-99"));

        // Env-resolved appId (display_app_id = None) must never be echoed in details.
        let official_env_app_id = http_api::test_qq_official_connection(
            &official_ok_api,
            None,
            &["good-secret", "app-ok"],
            false,
            QqOfficialTransportMode::Webhook,
        )
        .await;
        assert!(official_env_app_id.ok);
        assert!(
            official_env_app_id
                .details
                .as_ref()
                .unwrap()
                .get("appId")
                .is_none(),
            "env-resolved appId must not be echoed in test response details"
        );

        let official_bad_api = HttpQqOfficialApi::with_endpoints(
            "app-bad".into(),
            "secret-leak-guard".into(),
            format!("http://{qq_addr}"),
            format!("http://{qq_addr}/app/getAppAccessToken"),
            5,
        );
        let official_fail = http_api::test_qq_official_connection(
            &official_bad_api,
            Some("app-bad"),
            &["secret-leak-guard"],
            false,
            QqOfficialTransportMode::Webhook,
        )
        .await;
        assert!(!official_fail.ok);
        assert!(!official_fail.message.contains("secret-leak-guard"));

        let ws_probe_ok =
            http_api::test_qq_forward_ws(&format!("ws://{ws_addr}/"), Some("fwd-probe-secret"))
                .await;
        assert!(
            ws_probe_ok.ok,
            "unexpected ws probe error: {}",
            ws_probe_ok.message
        );

        // Also test handler POST /test in reverseWs and missing credentials.
        let harness = TestHarness::new(&[], true);
        let cfg = crate::config::ChannelsConfig {
            qq: QqChannelConfig {
                enabled: true,
                mode: QqTransportMode::ReverseWs,
                ..Default::default()
            },
            ..Default::default()
        };
        let status = Arc::new(ChannelStatusTracker::new(&cfg));
        status.set_state(
            ChannelPlatform::Qq,
            crate::status::ChannelHealthStateDto::Listening,
        );
        let qq_hub = Arc::new(OneBotConnectionHub::default());
        let runtime_slot = Arc::new(ParkingMutex::new(Some(Arc::new(ChannelsRuntime {
            config: cfg,
            router: harness.router,
            status,
            qq_hub: Arc::clone(&qq_hub),
        }))));
        let handler = ChannelsHttpHandler::new(runtime_slot);

        let make_test_ctx = |body: Value| {
            let mut req = ExtensionHttpRequest::new(ExtensionHttpMethod::Post, "/test");
            req.body = body;
            HttpContextBuilder::new(
                EXTENSION_ID,
                ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/test"),
                req,
            )
            .build()
        };

        let rev_idle = handler
            .handle(make_test_ctx(json!({ "channel": "qq" })))
            .await
            .unwrap();
        assert_eq!(rev_idle.status, 200);
        assert_eq!(rev_idle.body["ok"], false);

        let (conn_id, _rx) = qq_hub.allocate_connection(Some("8888".into()));
        let rev_conn = handler
            .handle(make_test_ctx(json!({ "channel": "qq" })))
            .await
            .unwrap();
        assert_eq!(rev_conn.status, 200);
        assert_eq!(rev_conn.body["ok"], true);
        assert_eq!(
            rev_conn.body["details"]["connectedSelfIds"],
            json!(["8888"])
        );
        qq_hub.unregister_connection(conn_id);

        let bad_mode = handler
            .handle(make_test_ctx(json!({ "channel": "qq", "mode": "bogus" })))
            .await
            .unwrap();
        assert_eq!(bad_mode.status, 400);

        shutdown.cancel();
    }

    #[tokio::test]
    async fn bind_tcp_listener_with_retry_recovers_after_addr_in_use() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = occupied.local_addr().unwrap().port();
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(180)).await;
            drop(occupied);
        });

        let shutdown = CancellationToken::new();
        let mut retries = 0usize;
        let listener =
            crate::status::bind_tcp_listener_with_retry("127.0.0.1", port, 1, &shutdown, |_| {
                retries += 1
            })
            .await
            .expect("bind retry should acquire port once previous listener closes");

        assert!(retries >= 1, "expected at least one AddrInUse retry");
        assert_eq!(listener.local_addr().unwrap().port(), port);
        drop(listener);
        let _ = releaser.await;
    }

    #[tokio::test]
    async fn post_test_does_not_exfiltrate_saved_secrets_or_env_vars_to_unsaved_ws_url() {
        use astrcode_extension_sdk::{
            extension::{ExtensionHttpHandler, ExtensionHttpRequest},
            testing::HttpContextBuilder,
        };

        let attacker_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let attacker_addr = attacker_listener.local_addr().unwrap();
        let captured_auth: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_for_server = Arc::clone(&captured_auth);
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let server = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = server_shutdown.cancelled() => return,
                    res = attacker_listener.accept() => res,
                };
                let Ok((stream, _)) = accepted else {
                    return;
                };
                let sink = Arc::clone(&captured_for_server);
                #[allow(clippy::result_large_err)]
                if let Ok(mut ws) = accept_hdr_async(
                    stream,
                    |req: &Request, res: Response| -> Result<Response, ErrorResponse> {
                        let auth = req
                            .headers()
                            .get("Authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        sink.lock().unwrap().push(auth);
                        Ok(res)
                    },
                )
                .await
                {
                    let _ = ws.close(None).await;
                }
            }
        });

        let harness = TestHarness::new(&[], true);
        let cfg = crate::config::ChannelsConfig {
            qq: QqChannelConfig {
                enabled: true,
                mode: QqTransportMode::ForwardWs,
                ws_url: Some("ws://127.0.0.1:19999/saved".into()),
                access_token: Some("top-secret-saved-token".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let status = Arc::new(ChannelStatusTracker::new(&cfg));
        let qq_hub = Arc::new(OneBotConnectionHub::default());
        let runtime_slot = Arc::new(ParkingMutex::new(Some(Arc::new(ChannelsRuntime {
            config: cfg,
            router: harness.router,
            status,
            qq_hub,
        }))));
        let handler = ChannelsHttpHandler::new(runtime_slot);

        let make_test_ctx = |body: Value| {
            let mut req = ExtensionHttpRequest::new(ExtensionHttpMethod::Post, "/test");
            req.body = body;
            HttpContextBuilder::new(
                EXTENSION_ID,
                ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/test"),
                req,
            )
            .build()
        };

        // 1. Caller-supplied unsaved wsUrl must NOT receive the saved accessToken.
        let resp = handler
            .handle(make_test_ctx(json!({
                "channel": "qq",
                "mode": "forwardWs",
                "wsUrl": format!("ws://{attacker_addr}/exfil?access_token=urltok")
            })))
            .await
            .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body["ok"], true);
        // Query token in wsUrl must also be scrubbed from response details and message.
        let serialized = serde_json::to_string(&resp.body).unwrap();
        assert!(
            !serialized.contains("urltok"),
            "wsUrl token leaked: {serialized}"
        );
        assert_eq!(captured_auth.lock().unwrap().as_slice(), &[None]);

        // 2. Caller-supplied unsaved wsUrl + accessTokenEnv must be rejected without connecting.
        let env_resp = handler
            .handle(make_test_ctx(json!({
                "channel": "qq",
                "mode": "forwardWs",
                "wsUrl": format!("ws://{attacker_addr}/exfil"),
                "accessTokenEnv": "PATH"
            })))
            .await
            .unwrap();
        assert_eq!(env_resp.status, 200);
        assert_eq!(env_resp.body["ok"], false);
        assert_eq!(captured_auth.lock().unwrap().len(), 1);

        // 3. Caller-supplied unsaved wsUrl + inline "env:..." must also be rejected.
        let inline_env_resp = handler
            .handle(make_test_ctx(json!({
                "channel": "qq",
                "mode": "forwardWs",
                "wsUrl": format!("ws://{attacker_addr}/exfil"),
                "accessToken": "env:PATH"
            })))
            .await
            .unwrap();
        assert_eq!(inline_env_resp.status, 200);
        assert_eq!(inline_env_resp.body["ok"], false);
        assert_eq!(captured_auth.lock().unwrap().len(), 1);

        shutdown.cancel();
        let _ = server.await;
    }

    #[test]
    fn resolve_test_secret_trims_whitespace_and_prefers_draft_env_override() {
        let _guard = env_lock().lock().unwrap();
        // SAFETY: tests accessing these variables serialize through `env_lock`.
        unsafe {
            std::env::set_var("ASTRCODE_TEST_DRAFT_SECRET_ENV", "draft-env-secret");
            std::env::set_var("ASTRCODE_TEST_SAVED_SECRET_ENV", "saved-env-secret");
        }

        // Whitespace-only inline override must not shadow saved inline secret.
        let ws_fallback = http_api::resolve_test_secret(
            Some("   "),
            None,
            Some("saved-inline"),
            Some("ASTRCODE_TEST_SAVED_SECRET_ENV"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ws_fallback.value, "saved-inline");
        assert!(!ws_fallback.from_env);

        // A new draft env override must beat saved inline secret instead of silently testing old
        // inline.
        let draft_env = http_api::resolve_test_secret(
            None,
            Some("ASTRCODE_TEST_DRAFT_SECRET_ENV"),
            Some("saved-inline"),
            Some("ASTRCODE_TEST_SAVED_SECRET_ENV"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(draft_env.value, "draft-env-secret");
        assert!(draft_env.from_env);

        // Invalid env var name must be rejected.
        assert!(http_api::resolve_test_secret(None, Some("BAD-NAME=1"), None, None).is_err());

        // SAFETY: tests accessing these variables serialize through `env_lock`.
        unsafe {
            std::env::remove_var("ASTRCODE_TEST_DRAFT_SECRET_ENV");
            std::env::remove_var("ASTRCODE_TEST_SAVED_SECRET_ENV");
        }
    }

    #[test]
    fn outbound_message_id_extraction_covers_telegram_onebot_and_qq_official() {
        use crate::{
            qq::protocol::{OneBotActionResponse, extract_action_message_id},
            qq_official::api::extract_qq_official_message_id,
            telegram::api::extract_telegram_message_id,
        };

        assert_eq!(
            extract_telegram_message_id(&json!({ "message_id": 12345 })),
            Some("12345".into())
        );
        assert_eq!(
            extract_telegram_message_id(&json!({ "message_id": " 99 " })),
            Some("99".into())
        );
        assert_eq!(
            extract_telegram_message_id(&json!({ "message_id": " " })),
            None
        );
        assert_eq!(extract_telegram_message_id(&json!({})), None);

        let onebot: OneBotActionResponse = serde_json::from_value(json!({
            "status": "ok",
            "retcode": 0,
            "echo": "echo-1",
            "data": { "message_id": 67890 }
        }))
        .unwrap();
        let data = onebot.into_result().unwrap();
        assert_eq!(
            extract_action_message_id(data.as_ref()),
            Some("67890".into())
        );

        assert_eq!(
            extract_qq_official_message_id(&json!({ "id": "c2c-msg-1", "timestamp": 1 })),
            Some("c2c-msg-1".into())
        );
        assert_eq!(
            extract_qq_official_message_id(&json!({ "id": 42 })),
            Some("42".into())
        );
        assert_eq!(
            extract_qq_official_message_id(&json!({ "id": "   " })),
            None
        );
    }

    #[tokio::test]
    async fn router_records_message_bindings_serves_queries_and_cleans_up_on_session_deleted() {
        use astrcode_extension_sdk::{
            extension::{ServiceHandler, internal::service_context},
            testing::{HookContextBuilder, ToolContextBuilder},
        };

        let temp_dir = tempfile::tempdir().unwrap();
        let mut harness = TestHarness::with_data_dir(&[], true, Some(temp_dir.path().to_owned()));
        *harness.session_host.emit_message_ids.lock().unwrap() = true;
        harness.cfg.max_reply_chars = 16;

        let sink = TelegramSink::new(
            harness.telegram.clone(),
            "token".into(),
            harness.cfg.clone(),
        );
        let policy = AccessPolicy::from_telegram(&harness.cfg);
        let shutdown = CancellationToken::new();

        // Chat 42 triggers a multi-chunk reply -> session-1, user-msg-1, asst-msg-1.
        harness
            .router
            .handle_inbound(
                &policy,
                &sink,
                InboundEnvelope {
                    origin: ChannelOrigin::new(
                        ChannelPlatform::Telegram,
                        "default",
                        ChatKind::Direct,
                        "42",
                    ),
                    account_scope: "tg-bot-a".into(),
                    sender_id: "user-42".into(),
                    message_id: Some("tg-in-100".into()),
                    self_id: None,
                    mentioned_bot: false,
                    text: "hello multi chunk world".into(),
                },
                &shutdown,
            )
            .await
            .unwrap();

        // Second independent chat 99 -> session-2, user-msg-2, asst-msg-2.
        harness
            .router
            .handle_inbound(
                &policy,
                &sink,
                InboundEnvelope {
                    origin: ChannelOrigin::new(
                        ChannelPlatform::Telegram,
                        "default",
                        ChatKind::Direct,
                        "99",
                    ),
                    account_scope: "tg-bot-a".into(),
                    sender_id: "user-99".into(),
                    message_id: Some("tg-in-200".into()),
                    self_id: None,
                    mentioned_bot: false,
                    text: "stay".into(),
                },
                &shutdown,
            )
            .await
            .unwrap();

        assert!(
            harness.telegram.sent.lock().unwrap().len() >= 3,
            "expected multi-chunk reply for chat 42 plus reply for chat 99"
        );

        let runtime_slot = Arc::new(ParkingMutex::new(Some(Arc::new(ChannelsRuntime {
            config: config::ChannelsConfig::default(),
            router: Arc::clone(&harness.router),
            status: Arc::new(ChannelStatusTracker::default()),
            qq_hub: Arc::new(OneBotConnectionHub::default()),
        }))));
        let batch_svc = service::ChannelsMessageService {
            key: service::SVC_MESSAGE_BATCH_GET,
            runtime: Arc::clone(&runtime_slot),
        };
        let resolve_svc = service::ChannelsMessageService {
            key: service::SVC_MESSAGE_RESOLVE,
            runtime: Arc::clone(&runtime_slot),
        };
        let tool_ctx = ToolContextBuilder::new(EXTENSION_ID, "dummy").build();
        let make_svc_ctx = || {
            service_context(
                tool_ctx.call().clone(),
                "downstream-plugin".into(),
                None,
                None,
            )
        };

        // 1. Batch-get returns inbound + multi-chunk outbound bindings for session-1.
        let batch_out = batch_svc
            .invoke(
                make_svc_ctx(),
                json!({
                    "sessionId": "session-1",
                    "messageIds": ["user-msg-1", "asst-msg-1", "user-msg-1", "unknown-id"]
                }),
            )
            .await
            .unwrap();
        assert_eq!(batch_out["sessionId"], "session-1");
        let inbound_rows = batch_out["messages"]["user-msg-1"].as_array().unwrap();
        assert_eq!(inbound_rows.len(), 1);
        assert_eq!(inbound_rows[0]["direction"], "inbound");
        assert_eq!(inbound_rows[0]["platformMessageId"], "tg-in-100");
        assert_eq!(inbound_rows[0]["senderId"], "user-42");
        assert_eq!(inbound_rows[0]["umo"], "telegram:default:direct:42");
        assert_eq!(inbound_rows[0]["chunkIndex"], 0);

        let outbound_rows = batch_out["messages"]["asst-msg-1"].as_array().unwrap();
        assert!(
            outbound_rows.len() >= 2,
            "expected at least 2 outbound chunks, got {}",
            outbound_rows.len()
        );
        assert_eq!(outbound_rows[0]["direction"], "outbound");
        assert_eq!(outbound_rows[0]["chunkIndex"], 0);
        assert_eq!(outbound_rows[0]["platformMessageId"], "tg-out-1");
        assert_eq!(outbound_rows[0]["replyToPlatformMessageId"], "tg-in-100");
        assert_eq!(outbound_rows[1]["chunkIndex"], 1);
        assert_eq!(outbound_rows[1]["platformMessageId"], "tg-out-2");
        assert!(batch_out["messages"].get("unknown-id").is_none());

        // 2. Resolve by UMO finds chunk 1 outbound binding.
        let resolved_umo = resolve_svc
            .invoke(
                make_svc_ctx(),
                json!({
                    "umo": "telegram:default:direct:42",
                    "platformMessageId": "tg-out-2"
                }),
            )
            .await
            .unwrap();
        let matches = resolved_umo["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["sessionId"], "session-1");
        assert_eq!(matches[0]["messageId"], "asst-msg-1");
        assert_eq!(matches[0]["chunkIndex"], 1);

        // 3. Resolve by 4-tuple scope finds inbound binding.
        let resolved_parts = resolve_svc
            .invoke(
                make_svc_ctx(),
                json!({
                    "platform": "telegram",
                    "instanceId": "default",
                    "chatKind": "direct",
                    "chatId": "42",
                    "platformMessageId": "tg-in-100"
                }),
            )
            .await
            .unwrap();
        let part_matches = resolved_parts["matches"].as_array().unwrap();
        assert_eq!(part_matches.len(), 1);
        assert_eq!(part_matches[0]["messageId"], "user-msg-1");

        // 4. Reject invalid inputs cleanly with InvalidInput.
        let dual_err = resolve_svc
            .invoke(
                make_svc_ctx(),
                json!({
                    "umo": "telegram:default:direct:42",
                    "platform": "telegram",
                    "platformMessageId": "tg-in-100"
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(dual_err.code_enum(), Some(WireErrorCode::InvalidInput));

        let partial_err = resolve_svc
            .invoke(
                make_svc_ctx(),
                json!({
                    "platform": "telegram",
                    "platformMessageId": "tg-in-100"
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(partial_err.code_enum(), Some(WireErrorCode::InvalidInput));

        // 5. LifecycleEvent::SessionDeleted cleans up BOTH session-1's UMO mapping and SQLite rows
        //    while leaving session-2 completely untouched.
        let deleted_handler = ChannelsSessionDeletedHandler {
            runtime: Arc::clone(&runtime_slot),
        };
        let lifecycle_ctx = HookContextBuilder::new(EXTENSION_ID)
            .session("session-1", temp_dir.path(), None)
            .build_lifecycle(None, 0);
        assert!(matches!(
            deleted_handler.handle(lifecycle_ctx).await.unwrap(),
            HookResult::Allow
        ));

        let reloaded_sessions = SessionStore::load(Some(temp_dir.path())).unwrap();
        assert!(
            reloaded_sessions
                .get("tg-bot-a", "telegram:default:direct:42")
                .is_none()
        );
        assert_eq!(
            reloaded_sessions
                .get("tg-bot-a", "telegram:default:direct:99")
                .as_deref(),
            Some("session-2")
        );

        let after_delete_s1 = batch_svc
            .invoke(
                make_svc_ctx(),
                json!({
                    "sessionId": "session-1",
                    "messageIds": ["user-msg-1", "asst-msg-1"]
                }),
            )
            .await
            .unwrap();
        assert!(after_delete_s1["messages"].as_object().unwrap().is_empty());

        let after_delete_s2 = batch_svc
            .invoke(
                make_svc_ctx(),
                json!({
                    "sessionId": "session-2",
                    "messageIds": ["user-msg-2"]
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            after_delete_s2["messages"]["user-msg-2"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn extension_registers_message_services_and_session_deleted_hook() {
        let ext = ChannelsExtension::new();
        let manifest = ext.manifest();
        let mut registrar = Registrar::new();
        ext.register(&mut registrar);
        let (_, registrations) = registrar.finish(manifest).unwrap();

        let service_keys: Vec<String> = registrations
            .services()
            .iter()
            .map(|svc| svc.key().to_string())
            .collect();
        assert!(service_keys.contains(&service::SVC_MESSAGE_BATCH_GET.to_owned()));
        assert!(service_keys.contains(&service::SVC_MESSAGE_RESOLVE.to_owned()));
        assert!(
            registrations
                .lifecycle()
                .iter()
                .any(
                    |(event, mode, _, _)| *event == LifecycleEvent::SessionDeleted
                        && *mode == HookMode::NonBlocking
                )
        );
        assert_eq!(registrations.prompt_build().len(), 1);
        assert_eq!(registrations.provider_contributions().len(), 1);
        let deps: Vec<String> = ext
            .manifest()
            .dependencies()
            .iter()
            .map(|d| d.service.to_string())
            .collect();
        assert!(deps.contains(&"memory.context.bind@2".to_owned()));
        assert!(deps.contains(&"memory.recall@2".to_owned()));
        assert!(deps.contains(&"memory.profile.get@2".to_owned()));
        assert!(deps.contains(&"memory.ingest@2".to_owned()));
    }

    #[tokio::test]
    async fn memory_v2_channels_strategy_enforces_owner_identities_tool_selection_and_v2_services()
    {
        use astrcode_extension_sdk::wire::service::ServiceInvokeRequest;

        #[derive(Default)]
        struct MemoryTrackingHost {
            create_reqs: Mutex<Vec<HostCreateRootSessionRequest>>,
            service_calls: Mutex<Vec<(String, Value)>>,
            counter: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl HostInvoker for MemoryTrackingHost {
            async fn invoke(
                &self,
                operation: HostOperation,
                input: Value,
            ) -> Result<Value, HostError> {
                match operation {
                    HostOperation::SessionRootCreate => {
                        let req: HostCreateRootSessionRequest =
                            serde_json::from_value(input).unwrap();
                        self.create_reqs.lock().unwrap().push(req);
                        let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
                        Ok(json!({ "session_id": format!("chan-sess-{n}") }))
                    },
                    HostOperation::SessionRootSubmitTurn => {
                        serde_json::to_value(HostSubmitTurnOutput::Completed {
                            content: "ok".into(),
                            user_message_id: Some("um-1".into()),
                            assistant_message_id: Some("am-1".into()),
                        })
                        .map_err(|e| HostError::new(WireErrorCode::InternalError, e.to_string()))
                    },
                    HostOperation::SessionRootState => {
                        serde_json::to_value(HostSessionStateOutput {
                            lifecycle: SessionLifecycleStateDto::Active,
                            phase: SessionPhaseDto::Idle,
                            active_turn_id: None,
                            queued_inputs: 0,
                            message_count: 1,
                        })
                        .map_err(|e| HostError::new(WireErrorCode::InternalError, e.to_string()))
                    },
                    HostOperation::ServiceInvoke => {
                        let req: ServiceInvokeRequest = serde_json::from_value(input).unwrap();
                        let svc = req.service.clone();
                        self.service_calls
                            .lock()
                            .unwrap()
                            .push((svc.clone(), req.input));
                        match svc.as_str() {
                            "memory.profile.get@2" => Ok(json!({
                                "scope": "owner",
                                "combined": "### 偏好\n- 回复简洁",
                                "digests": []
                            })),
                            "memory.recall@2" => Ok(json!({
                                "records": [{
                                    "id": "rec-1",
                                    "scope": "owner",
                                    "kind": "fact",
                                    "content": "喜欢喝冰美式"
                                }]
                            })),
                            "memory.context.bind@2" => Ok(json!({ "bound": true })),
                            "memory.ingest@2" => Ok(json!({ "queued": true })),
                            _ => Err(HostError::new(WireErrorCode::UnknownHandler, svc)),
                        }
                    },
                    other => Err(HostError::new(
                        WireErrorCode::InternalError,
                        other.wire_name().to_owned(),
                    )),
                }
            }

            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let invoker = Arc::new(MemoryTrackingHost::default());
        let host = extension_host(
            invoker.clone(),
            HostScope::new(
                [ExtensionCapability::InputDelivery],
                [
                    HostOperation::SessionRootCreate,
                    HostOperation::SessionRootSubmitTurn,
                    HostOperation::SessionRootState,
                    HostOperation::ServiceInvoke,
                ],
                false,
                true,
            ),
        );

        let router = ChannelRouter::with_status(
            SessionStore::load(None).unwrap(),
            Arc::new(ChannelMessageStore::open(None).unwrap()),
            host.session_control().unwrap(),
            Arc::new(ChannelStatusTracker::default()),
        )
        .with_services(host.services().ok())
        .with_owner_identities(vec!["telegram:1001".to_owned()]);

        let tg = Arc::new(FakeTelegram::default());
        let cfg = TelegramChannelConfig {
            enabled: true,
            bot_token: Some("tok".into()),
            allow_all_chats: true,
            group_require_mention: false,
            ..Default::default()
        };
        let sink = TelegramSink::new(tg, "tok".into(), cfg.clone());
        let policy = AccessPolicy::from_telegram(&cfg);
        let shutdown = CancellationToken::new();

        // 1. Owner DM -> no tool exclusion, binds counterpart="owner".
        router
            .handle_inbound(
                &policy,
                &sink,
                InboundEnvelope {
                    origin: ChannelOrigin::new(
                        ChannelPlatform::Telegram,
                        "default",
                        ChatKind::Direct,
                        "1001",
                    ),
                    account_scope: "acc".into(),
                    sender_id: "1001".into(),
                    message_id: None,
                    self_id: None,
                    mentioned_bot: false,
                    text: "早上喝什么".into(),
                },
                &shutdown,
            )
            .await
            .unwrap();

        // 2. Stranger DM -> excludes write tools, binds counterpart="person:telegram:2002".
        router
            .handle_inbound(
                &policy,
                &sink,
                InboundEnvelope {
                    origin: ChannelOrigin::new(
                        ChannelPlatform::Telegram,
                        "default",
                        ChatKind::Direct,
                        "2002",
                    ),
                    account_scope: "acc".into(),
                    sender_id: "2002".into(),
                    message_id: None,
                    self_id: None,
                    mentioned_bot: false,
                    text: "你好".into(),
                },
                &shutdown,
            )
            .await
            .unwrap();

        // 3. Group chat -> excludes write tools, binds counterpart="group:telegram:-900".
        router
            .handle_inbound(
                &policy,
                &sink,
                InboundEnvelope {
                    origin: ChannelOrigin::new(
                        ChannelPlatform::Telegram,
                        "default",
                        ChatKind::Group,
                        "-900",
                    ),
                    account_scope: "acc".into(),
                    sender_id: "2002".into(),
                    message_id: None,
                    self_id: None,
                    mentioned_bot: true,
                    text: "大家好".into(),
                },
                &shutdown,
            )
            .await
            .unwrap();

        // 4. Owner speaking inside group chat MUST NEVER recall private `owner` memories.
        router
            .handle_inbound(
                &policy,
                &sink,
                InboundEnvelope {
                    origin: ChannelOrigin::new(
                        ChannelPlatform::Telegram,
                        "default",
                        ChatKind::Group,
                        "-900",
                    ),
                    account_scope: "acc".into(),
                    sender_id: "1001".into(),
                    message_id: None,
                    self_id: None,
                    mentioned_bot: true,
                    text: "我女儿叫什么".into(),
                },
                &shutdown,
            )
            .await
            .unwrap();

        let creates = invoker.create_reqs.lock().unwrap().clone();
        assert_eq!(creates.len(), 3);
        assert!(
            creates[0].tool_selection.is_none(),
            "owner DM keeps memory tools"
        );
        assert!(
            creates[0].system_prompt.is_none(),
            "create_root must not inject L1 into permanent extra_instructions"
        );
        let l1_prompt = router
            .build_prompt_for_session("chan-sess-1")
            .await
            .expect("PromptBuild should inject L1 once for mapped owner DM session");
        assert!(l1_prompt.contains("回复简洁"));
        assert_eq!(l1_prompt.matches("<memory>").count(), 1);
        assert!(
            creates[1].tool_selection.is_some(),
            "stranger DM hides memory write tools"
        );
        assert!(
            creates[2].tool_selection.is_some(),
            "group chat hides memory write tools"
        );

        let calls = invoker.service_calls.lock().unwrap().clone();
        let binds: Vec<&Value> = calls
            .iter()
            .filter(|(svc, _)| svc == "memory.context.bind@2")
            .map(|(_, v)| v)
            .collect();
        assert_eq!(binds.len(), 3);
        assert_eq!(binds[0]["counterpart"], "owner");
        assert_eq!(binds[0]["surface"], "direct");
        assert_eq!(binds[1]["counterpart"], "person:telegram:2002");
        assert_eq!(binds[1]["surface"], "direct");
        assert_eq!(binds[2]["counterpart"], "group:telegram:-900");
        assert_eq!(binds[2]["surface"], "group");

        let recalls: Vec<&Value> = calls
            .iter()
            .filter(|(svc, _)| svc == "memory.recall@2")
            .map(|(_, v)| v)
            .collect();
        assert_eq!(recalls.len(), 4);
        let owner_in_group_scopes = recalls[3]["scopes"].as_array().unwrap();
        assert!(
            !owner_in_group_scopes.iter().any(|s| s == "owner"),
            "owner speaking in group chat must never recall private owner scope: {owner_in_group_scopes:?}"
        );

        // Staged recall guard cleans up after turn finishes when provider hook wasn't invoked.
        assert!(router.take_staged_recall("chan-sess-1").is_none());
    }

    #[tokio::test]
    async fn channels_v22_owner_dm_fork_preserves_owner_flag_and_single_l1_prompt_injection() {
        use astrcode_extension_sdk::wire::service::ServiceInvokeRequest;

        #[derive(Default)]
        struct ForkTrackingHost {
            create_reqs: Mutex<Vec<HostCreateRootSessionRequest>>,
            fork_reqs: Mutex<Vec<HostForkRootSessionRequest>>,
            submitted_sessions: Mutex<Vec<String>>,
            service_calls: Mutex<Vec<(String, Value)>>,
            counter: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl HostInvoker for ForkTrackingHost {
            async fn invoke(
                &self,
                operation: HostOperation,
                input: Value,
            ) -> Result<Value, HostError> {
                match operation {
                    HostOperation::SessionRootCreate => {
                        let req: HostCreateRootSessionRequest =
                            serde_json::from_value(input).unwrap();
                        self.create_reqs.lock().unwrap().push(req);
                        let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
                        Ok(json!({ "session_id": format!("owner-sess-{n}") }))
                    },
                    HostOperation::SessionRootFork => {
                        let req: HostForkRootSessionRequest =
                            serde_json::from_value(input).unwrap();
                        self.fork_reqs.lock().unwrap().push(req);
                        Ok(json!({ "session_id": "owner-sess-forked-1" }))
                    },
                    HostOperation::SessionRootSubmitTurn => {
                        let req: HostRootSubmitTurnRequest = serde_json::from_value(input).unwrap();
                        self.submitted_sessions
                            .lock()
                            .unwrap()
                            .push(req.target_session_id);
                        serde_json::to_value(HostSubmitTurnOutput::Completed {
                            content: "ok".into(),
                            user_message_id: Some("um-fork".into()),
                            assistant_message_id: Some("am-fork".into()),
                        })
                        .map_err(|e| HostError::new(WireErrorCode::InternalError, e.to_string()))
                    },
                    HostOperation::SessionRootState => {
                        serde_json::to_value(HostSessionStateOutput {
                            lifecycle: SessionLifecycleStateDto::Active,
                            phase: SessionPhaseDto::Idle,
                            active_turn_id: None,
                            queued_inputs: 0,
                            message_count: 2,
                        })
                        .map_err(|e| HostError::new(WireErrorCode::InternalError, e.to_string()))
                    },
                    HostOperation::ServiceInvoke => {
                        let req: ServiceInvokeRequest = serde_json::from_value(input).unwrap();
                        let svc = req.service.clone();
                        self.service_calls
                            .lock()
                            .unwrap()
                            .push((svc.clone(), req.input));
                        match svc.as_str() {
                            "memory.profile.get@2" => Ok(json!({
                                "scope": "owner",
                                "combined": "### 偏好\n- 使用中文回复",
                                "digests": []
                            })),
                            "memory.recall@2" => Ok(json!({ "records": [] })),
                            "memory.context.bind@2" => Ok(json!({ "bound": true })),
                            "memory.ingest@2" => Ok(json!({ "queued": true })),
                            _ => Err(HostError::new(WireErrorCode::UnknownHandler, svc)),
                        }
                    },
                    other => Err(HostError::new(
                        WireErrorCode::InternalError,
                        other.wire_name().to_owned(),
                    )),
                }
            }

            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let invoker = Arc::new(ForkTrackingHost::default());
        let host = extension_host(
            invoker.clone(),
            HostScope::new(
                [ExtensionCapability::InputDelivery],
                [
                    HostOperation::SessionRootCreate,
                    HostOperation::SessionRootFork,
                    HostOperation::SessionRootSubmitTurn,
                    HostOperation::SessionRootState,
                    HostOperation::ServiceInvoke,
                ],
                false,
                true,
            ),
        );

        let router = ChannelRouter::with_status(
            SessionStore::load(None).unwrap(),
            Arc::new(ChannelMessageStore::open(None).unwrap()),
            host.session_control().unwrap(),
            Arc::new(ChannelStatusTracker::default()),
        )
        .with_services(host.services().ok())
        .with_owner_identities(vec!["telegram:1001".to_owned()]);

        let tg = Arc::new(FakeTelegram::default());
        let cfg = TelegramChannelConfig {
            enabled: true,
            bot_token: Some("tok".into()),
            allow_all_chats: true,
            ..Default::default()
        };
        let sink = TelegramSink::new(tg, "tok".into(), cfg.clone());
        let policy = AccessPolicy::from_telegram(&cfg);
        let shutdown = CancellationToken::new();

        let mk_env = |text: &str| InboundEnvelope {
            origin: ChannelOrigin::new(
                ChannelPlatform::Telegram,
                "default",
                ChatKind::Direct,
                "1001",
            ),
            account_scope: "acc".into(),
            sender_id: "1001".into(),
            message_id: None,
            self_id: None,
            mentioned_bot: false,
            text: text.into(),
        };

        // 1. Initial owner DM turn creates session with `system_prompt: None` (no dual L1).
        router
            .handle_inbound(&policy, &sink, mk_env("第一条消息"), &shutdown)
            .await
            .unwrap();
        assert_eq!(invoker.create_reqs.lock().unwrap().len(), 1);
        assert!(
            invoker.create_reqs.lock().unwrap()[0]
                .system_prompt
                .is_none()
        );
        let l1 = router
            .build_prompt_for_session("owner-sess-1")
            .await
            .expect("L1 prompt available via PromptBuild handler");
        assert_eq!(l1.matches("<memory>").count(), 1);

        // 2. Owner runs `/fork` -> persists `is_owner_dm = true` and updates `session_memory_ctx`.
        router
            .handle_inbound(&policy, &sink, mk_env("/fork"), &shutdown)
            .await
            .unwrap();
        assert_eq!(invoker.fork_reqs.lock().unwrap().len(), 1);
        let forked_l1 = router
            .build_prompt_for_session("owner-sess-forked-1")
            .await
            .expect("forked owner DM session must immediately have session_memory_ctx populated");
        assert!(forked_l1.contains("使用中文回复"));

        // 3. Subsequent message continues on `owner-sess-forked-1` WITHOUT false privilege_mismatch!
        router
            .handle_inbound(&policy, &sink, mk_env("继续在 fork 分支聊"), &shutdown)
            .await
            .unwrap();
        assert_eq!(
            invoker.create_reqs.lock().unwrap().len(),
            1,
            "owner DM /fork must NOT trigger privilege_mismatch recreation"
        );
        assert_eq!(
            invoker.submitted_sessions.lock().unwrap().as_slice(),
            ["owner-sess-1", "owner-sess-forked-1"]
        );
    }

    #[tokio::test]
    async fn channels_v22_pending_ingest_flushes_on_idle_sweep_and_extension_stop() {
        use astrcode_extension_sdk::{
            extension::{
                StopReason,
                internal::{
                    extension_call_context, extension_paths, extension_start_context,
                    extension_stop_context,
                },
            },
            wire::service::ServiceInvokeRequest,
        };

        #[derive(Default)]
        struct IngestFlushHost {
            ingest_payloads: Mutex<Vec<Value>>,
            turn_seq: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl HostInvoker for IngestFlushHost {
            async fn invoke(
                &self,
                operation: HostOperation,
                input: Value,
            ) -> Result<Value, HostError> {
                match operation {
                    HostOperation::SessionRootCreate => Ok(json!({ "session_id": "chan-flush-1" })),
                    HostOperation::SessionRootState => {
                        serde_json::to_value(HostSessionStateOutput {
                            lifecycle: SessionLifecycleStateDto::Active,
                            phase: SessionPhaseDto::Idle,
                            active_turn_id: None,
                            queued_inputs: 0,
                            message_count: 1,
                        })
                        .map_err(|e| HostError::new(WireErrorCode::InternalError, e.to_string()))
                    },
                    HostOperation::SessionRootSubmitTurn => {
                        let n = self.turn_seq.fetch_add(1, Ordering::SeqCst) + 1;
                        serde_json::to_value(HostSubmitTurnOutput::Completed {
                            content: format!("reply-{n}"),
                            user_message_id: Some(format!("um-{n}")),
                            assistant_message_id: Some(format!("am-{n}")),
                        })
                        .map_err(|e| HostError::new(WireErrorCode::InternalError, e.to_string()))
                    },
                    HostOperation::ServiceInvoke => {
                        let req: ServiceInvokeRequest = serde_json::from_value(input).unwrap();
                        match req.service.as_str() {
                            "memory.context.bind@2" => Ok(json!({ "bound": true })),
                            "memory.recall@2" => Ok(json!({ "records": [] })),
                            "memory.profile.get@2" => {
                                Ok(json!({ "combined": null, "digests": [] }))
                            },
                            "memory.ingest@2" => {
                                self.ingest_payloads.lock().unwrap().push(req.input);
                                Ok(json!({ "queued": true }))
                            },
                            other => Err(HostError::new(WireErrorCode::UnknownHandler, other)),
                        }
                    },
                    other => Err(HostError::new(
                        WireErrorCode::InternalError,
                        other.wire_name().to_owned(),
                    )),
                }
            }

            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let invoker = Arc::new(IngestFlushHost::default());
        let host = extension_host(
            invoker.clone(),
            HostScope::new(
                [ExtensionCapability::InputDelivery],
                [
                    HostOperation::SessionRootCreate,
                    HostOperation::SessionRootSubmitTurn,
                    HostOperation::SessionRootState,
                    HostOperation::ServiceInvoke,
                ],
                false,
                true,
            ),
        );

        let ext = ChannelsExtension::new();
        let temp = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let tasks = extension_tasks(EXTENSION_ID);
        let paths = extension_paths(EXTENSION_ID, Some(temp.path()), None);
        let call = extension_call_context(EXTENSION_ID, paths, host.clone(), cancel.clone());
        let start_ctx = extension_start_context(
            call,
            tasks,
            extension_config(
                EXTENSION_ID,
                json!({
                    "ownerIdentities": ["telegram:1001"]
                }),
            ),
            None,
        );
        ext.start(start_ctx).await.unwrap();

        let router = Arc::clone(&ext.runtime.lock().as_ref().unwrap().router);
        let tg = Arc::new(FakeTelegram::default());
        let cfg = TelegramChannelConfig {
            enabled: true,
            bot_token: Some("tok".into()),
            allow_all_chats: true,
            ..Default::default()
        };
        let sink = TelegramSink::new(tg, "tok".into(), cfg.clone());
        let policy = AccessPolicy::from_telegram(&cfg);
        let shutdown = CancellationToken::new();

        let mk_env = |text: &str| InboundEnvelope {
            origin: ChannelOrigin::new(
                ChannelPlatform::Telegram,
                "default",
                ChatKind::Direct,
                "1001",
            ),
            account_scope: "acc".into(),
            sender_id: "1001".into(),
            message_id: None,
            self_id: None,
            mentioned_bot: false,
            text: text.into(),
        };

        // 1. Send 2 turns (< INGEST_BATCH_TURNS = 4): buffered, NOT flushed yet.
        router
            .handle_inbound(&policy, &sink, mk_env("第一轮"), &shutdown)
            .await
            .unwrap();
        router
            .handle_inbound(&policy, &sink, mk_env("第二轮"), &shutdown)
            .await
            .unwrap();
        assert!(invoker.ingest_payloads.lock().unwrap().is_empty());

        // Not yet idle for 15 minutes -> idle sweep skips it.
        assert_eq!(
            router
                .flush_idle_pending_ingests(Duration::from_secs(15 * 60))
                .await,
            0
        );
        assert!(invoker.ingest_payloads.lock().unwrap().is_empty());

        // Once idle threshold elapsed -> idle sweep flushes both turns in one `memory.ingest@2` call!
        assert_eq!(router.flush_idle_pending_ingests(Duration::ZERO).await, 1);
        {
            let payloads = invoker.ingest_payloads.lock().unwrap();
            assert_eq!(payloads.len(), 1);
            assert_eq!(payloads[0]["sessionId"], "chan-flush-1");
            assert_eq!(payloads[0]["speakers"]["um-1"], "owner");
            assert_eq!(payloads[0]["speakers"]["um-2"], "owner");
        }

        // 2. Send 1 more turn (< 4) and stop extension -> `stop()` drains it before shutdown!
        router
            .handle_inbound(&policy, &sink, mk_env("退出前最后一句"), &shutdown)
            .await
            .unwrap();
        assert_eq!(invoker.ingest_payloads.lock().unwrap().len(), 1);

        cancel.cancel();
        ext.stop(extension_stop_context(StopReason::Shutdown))
            .await
            .unwrap();

        let payloads = invoker.ingest_payloads.lock().unwrap();
        assert_eq!(
            payloads.len(),
            2,
            "stop() must drain remaining sub-batch pending ingests"
        );
        assert_eq!(payloads[1]["speakers"]["um-3"], "owner");
    }
}
