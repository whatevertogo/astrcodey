// Each integration-test binary imports this shared module independently.
#![allow(dead_code)]

use std::{ops::Deref, sync::Arc};

use astrcode_core::{
    config::{
        AgentSettings, ContextSettings, EffectiveConfig, ExtensionSettings, LlmSettings,
        ProviderAuthScheme, ProviderWireFormat, SessionModelOverride,
    },
    event::{Event, PersistedSystemPrompt},
    llm::{LlmProvider, ModelProviderResolver},
    runtime_ports::{NoopRuntimePorts, PromptContributor, ToolCatalogProvider, TurnHooks},
    sandbox::SandboxSettings,
    tool::SessionToolSelection,
    types::{SessionId, new_session_id},
};
use astrcode_session::{
    Session, SessionCreateParams, SessionError, SessionEventObserver, SessionEventSink,
    SessionExtensionPorts, SessionRuntimeServices, SessionRuntimeState,
};
use astrcode_storage::{SessionStore, in_memory::InMemoryEventStore};
use tokio::sync::mpsc;

pub struct ChannelObserver(mpsc::UnboundedSender<Arc<Event>>);

impl ChannelObserver {
    pub fn new(tx: mpsc::UnboundedSender<Arc<Event>>) -> Arc<Self> {
        Arc::new(Self(tx))
    }
}

impl SessionEventObserver for ChannelObserver {
    fn publish(&self, event: Arc<Event>) {
        let _ = self.0.send(event);
    }
}

/// Integration-test session harness owning a temporary working directory via RAII.
pub struct TestSession {
    pub session: Session,
    pub store: Arc<InMemoryEventStore>,
    pub services: Arc<SessionRuntimeServices>,
    pub events_rx: Option<mpsc::UnboundedReceiver<Arc<Event>>>,
    _working_dir: Option<tempfile::TempDir>,
}

impl TestSession {
    pub fn store_port(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }
}

impl Deref for TestSession {
    type Target = Session;

    fn deref(&self) -> &Self::Target {
        &self.session
    }
}

pub struct TestSessionBuilder {
    llm: Arc<dyn LlmProvider>,
    context: ContextSettings,
    sandbox: SandboxSettings,
    store: Option<Arc<InMemoryEventStore>>,
    services: Option<Arc<SessionRuntimeServices>>,
    provider_resolver: Option<Arc<dyn ModelProviderResolver>>,
    tool_catalog: Option<Arc<dyn ToolCatalogProvider>>,
    prompt_contributor: Option<Arc<dyn PromptContributor>>,
    turn_hooks: Option<Arc<dyn TurnHooks>>,
    with_events: bool,
    working_dir: Option<String>,
    model_override: Option<SessionModelOverride>,
    parent_session_id: Option<SessionId>,
    tool_selection: Option<SessionToolSelection>,
    extra_system_prompt: Option<String>,
    initial_system_prompt: Option<PersistedSystemPrompt>,
}

impl TestSessionBuilder {
    pub fn new(llm: Arc<dyn LlmProvider>) -> Self {
        Self {
            llm,
            context: ContextSettings::default(),
            sandbox: SandboxSettings::default(),
            store: None,
            services: None,
            provider_resolver: None,
            tool_catalog: None,
            prompt_contributor: None,
            turn_hooks: None,
            with_events: false,
            working_dir: None,
            model_override: None,
            parent_session_id: None,
            tool_selection: None,
            extra_system_prompt: None,
            initial_system_prompt: None,
        }
    }

    pub fn context(mut self, context: ContextSettings) -> Self {
        self.context = context;
        self
    }

    pub fn sandbox(mut self, sandbox: SandboxSettings) -> Self {
        self.sandbox = sandbox;
        self
    }

    pub fn store(mut self, store: Arc<InMemoryEventStore>) -> Self {
        self.store = Some(store);
        self
    }

    pub fn services(mut self, services: Arc<SessionRuntimeServices>) -> Self {
        self.services = Some(services);
        self
    }

    pub fn provider_resolver(mut self, resolver: Arc<dyn ModelProviderResolver>) -> Self {
        self.provider_resolver = Some(resolver);
        self
    }

    pub fn tool_catalog(mut self, tool_catalog: Arc<dyn ToolCatalogProvider>) -> Self {
        self.tool_catalog = Some(tool_catalog);
        self
    }

    pub fn prompt_contributor(mut self, prompt_contributor: Arc<dyn PromptContributor>) -> Self {
        self.prompt_contributor = Some(prompt_contributor);
        self
    }

    pub fn turn_hooks(mut self, turn_hooks: Arc<dyn TurnHooks>) -> Self {
        self.turn_hooks = Some(turn_hooks);
        self
    }

    pub fn with_event_channel(mut self) -> Self {
        self.with_events = true;
        self
    }

    pub fn working_dir(mut self, working_dir: impl Into<String>) -> Self {
        self.working_dir = Some(working_dir.into());
        self
    }

    pub fn model_override(mut self, model_override: SessionModelOverride) -> Self {
        self.model_override = Some(model_override);
        self
    }

    pub fn parent_session_id(mut self, parent_session_id: SessionId) -> Self {
        self.parent_session_id = Some(parent_session_id);
        self
    }

    pub fn tool_selection(mut self, tool_selection: SessionToolSelection) -> Self {
        self.tool_selection = Some(tool_selection);
        self
    }

    pub fn extra_system_prompt(mut self, extra: impl Into<String>) -> Self {
        self.extra_system_prompt = Some(extra.into());
        self
    }

    pub fn initial_system_prompt(mut self, prompt: PersistedSystemPrompt) -> Self {
        self.initial_system_prompt = Some(prompt);
        self
    }

    pub async fn try_build(self) -> Result<TestSession, SessionError> {
        let store = self
            .store
            .unwrap_or_else(|| Arc::new(InMemoryEventStore::new()));
        let services = match self.services {
            Some(services) => services,
            None => {
                let extension_ports = if self.tool_catalog.is_some()
                    || self.prompt_contributor.is_some()
                    || self.turn_hooks.is_some()
                {
                    let noop = Arc::new(NoopRuntimePorts);
                    SessionExtensionPorts::from_immutable_ports(
                        self.tool_catalog.unwrap_or_else(|| noop.clone()),
                        self.prompt_contributor.unwrap_or_else(|| noop.clone()),
                        self.turn_hooks.unwrap_or_else(|| noop.clone()),
                        noop,
                    )
                } else {
                    SessionExtensionPorts::default()
                };
                let config = effective_config(self.context, self.sandbox);
                match self.provider_resolver {
                    Some(resolver) => Arc::new(SessionRuntimeServices::new_with_resolver(
                        self.llm,
                        config,
                        extension_ports,
                        resolver,
                    )),
                    None => Arc::new(SessionRuntimeServices::new(
                        self.llm,
                        config,
                        extension_ports,
                    )),
                }
            },
        };
        let session_id = new_session_id();
        let store_port: Arc<dyn SessionStore> = store.clone();
        let (runtime, events_rx) = if self.with_events {
            let (tx, rx) = mpsc::unbounded_channel();
            let sink = Arc::new(SessionEventSink::new(ChannelObserver::new(tx)));
            (
                Arc::new(SessionRuntimeState::new_with_event_sink(
                    session_id, store_port, sink,
                )),
                Some(rx),
            )
        } else {
            (
                Arc::new(SessionRuntimeState::new(session_id, store_port)),
                None,
            )
        };
        let (working_dir, tempdir) = match self.working_dir {
            Some(dir) => (dir, None),
            None => {
                let dir = tempfile::tempdir().expect("create test tempdir");
                (dir.path().to_string_lossy().into_owned(), Some(dir))
            },
        };
        let session = Session::create_with_params(SessionCreateParams {
            working_dir,
            model_id: "mock-model".into(),
            model_override: self.model_override,
            parent_session_id: self.parent_session_id,
            tool_selection: self.tool_selection,
            source_extension: None,
            extra_system_prompt: self.extra_system_prompt,
            initial_system_prompt: self.initial_system_prompt,
            runtime,
            runtime_services: Arc::clone(&services),
        })
        .await?;
        Ok(TestSession {
            session,
            store,
            services,
            events_rx,
            _working_dir: tempdir,
        })
    }

    pub async fn build(self) -> TestSession {
        self.try_build().await.expect("create test session")
    }
}

fn effective_config(context: ContextSettings, sandbox: SandboxSettings) -> EffectiveConfig {
    let llm = LlmSettings {
        provider_kind: "mock".into(),
        base_url: String::new(),
        api_key: String::new(),
        wire_format: ProviderWireFormat::OpenAiChatCompletions,
        auth_scheme: ProviderAuthScheme::Bearer,
        model_id: "mock-model".into(),
        max_tokens: 1024,
        context_limit: 200_000,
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
    };
    EffectiveConfig {
        llm,
        context,
        agent: AgentSettings::default(),
        workspace: Default::default(),
        permissions: Default::default(),
        sandbox,
        extensions: ExtensionSettings::default(),
    }
}
