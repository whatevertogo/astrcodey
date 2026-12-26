use std::sync::Arc;

use astrcode_core::{
    config::{
        AgentSettings, ContextSettings, EffectiveConfig, ExtensionSettings, LlmSettings,
        ProviderAuthScheme, ProviderWireFormat,
    },
    event::{
        DurableEvent, DurableEventPayload, Event, PersistedSystemPrompt, RenderedSystemPrompt,
        SessionStarted, StoredEvent, SystemPromptSource,
    },
    llm::{LlmProvider, testing::NeverLlm},
    runtime_ports::{NoopRuntimePorts, TurnHooks},
    tool::SessionToolSelection,
    types::SessionId,
};
use astrcode_session_projection::{SessionReadModel, replay};
use tokio::sync::mpsc;

pub(crate) fn read_model(session_id: SessionId) -> SessionReadModel {
    let started = DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::SessionStarted(SessionStarted {
            working_dir: "/workspace".into(),
            model_id: "model".into(),
            model_override: None,
            parent: None,
            tool_selection: SessionToolSelection::default(),
            source_extension: None,
            initial_system_prompt: PersistedSystemPrompt {
                prompt: RenderedSystemPrompt::dynamic_only("system"),
                extra_system_prompt: None,
                source: SystemPromptSource::Native,
            },
        }),
    );

    replay(session_id, &[StoredEvent::new(0, started)]).unwrap()
}

/// 统一的 mock LlmSettings，避免各测试重复完整字段字面量。
pub(crate) fn test_llm_settings() -> LlmSettings {
    LlmSettings {
        provider_kind: "mock".into(),
        base_url: String::new(),
        api_key: String::new(),
        wire_format: ProviderWireFormat::OpenAiChatCompletions,
        auth_scheme: ProviderAuthScheme::Bearer,
        model_id: "mock-model".into(),
        max_tokens: 1024,
        context_limit: 1024,
        connect_timeout_secs: 1,
        read_timeout_secs: 1,
        max_retries: 0,
        retry_base_delay_ms: 0,
        supports_prompt_cache_key: false,
        supports_stream_usage: false,
        supports_strict_tool_use: false,
        prompt_cache_retention: None,
        thinking: Default::default(),
        thinking_capability: None,
        thinking_configured: false,
    }
}

/// 统一的 mock EffectiveConfig。
pub(crate) fn test_effective_config(context: ContextSettings) -> EffectiveConfig {
    let llm = test_llm_settings();
    EffectiveConfig {
        llm,
        context,
        agent: AgentSettings::default(),
        workspace: Default::default(),
        permissions: Default::default(),
        sandbox: Default::default(),
        extensions: ExtensionSettings::default(),
    }
}

/// 事件观察者桩：转发到 mpsc 通道供断言。
pub(crate) struct ChannelObserver(mpsc::UnboundedSender<Arc<Event>>);

impl ChannelObserver {
    pub(crate) fn new(tx: mpsc::UnboundedSender<Arc<Event>>) -> Arc<Self> {
        Arc::new(Self(tx))
    }
}

impl crate::SessionEventObserver for ChannelObserver {
    fn publish(&self, event: Arc<Event>) {
        let _ = self.0.send(event);
    }
}

/// 用 mock LLM + mock 配置构建 runtime services（不触发 auto-compact）。
pub(crate) fn test_runtime_services() -> Arc<crate::SessionRuntimeServices> {
    test_runtime_services_with_hooks(Arc::new(NoopRuntimePorts))
}

/// 用 mock LLM + mock 配置 + 自定义 hooks 构建 runtime services。
pub(crate) fn test_runtime_services_with_hooks(
    turn_hooks: Arc<dyn TurnHooks>,
) -> Arc<crate::SessionRuntimeServices> {
    let llm: Arc<dyn LlmProvider> = Arc::new(NeverLlm::new("test does not call the LLM"));
    let noop = Arc::new(NoopRuntimePorts);
    let context = ContextSettings {
        auto_compact_enabled: false,
        ..ContextSettings::default()
    };
    Arc::new(crate::SessionRuntimeServices::new(
        llm,
        test_effective_config(context),
        crate::SessionExtensionPorts::from_immutable_ports(
            noop.clone(),
            noop.clone(),
            turn_hooks,
            noop,
        ),
    ))
}
