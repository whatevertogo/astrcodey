//! 跨 session 共享的运行时能力。
//!
//! `SessionRuntimeServices` 聚合所有 session 都需要的基础设施引用：LLM、扩展、上下文组装器
//! 以及当前生效的配置。Session 创建时持有 `Arc<SessionRuntimeServices>`，运行 turn 时按需读取。
//!
//! 配置相关能力按 generation 原子热替换。每个 turn 固定一代 effective config、provider 与
//! context assembler，避免配置重载时混用不同代的运行时对象。
//! 快路径读取使用 `ArcSwap`，避免每个 turn 为获取快照进入读锁。

use std::sync::Arc;

use arc_swap::ArcSwap;
use astrcode_context::{ContextAssembler, context_assembler::LlmContextAssembler};
use astrcode_core::{
    config::{EffectiveConfig, ModelSelection, SessionModelOverride},
    llm::{
        ConfiguredModelInfo, LlmError, LlmEvent, LlmMessage, LlmProvider, LlmRequest, ModelLimits,
        ModelProviderResolver, ProviderInputTokenCount,
    },
    runtime_ports::{RuntimeSnapshotState, TurnExtensionView},
    tool::ToolDefinition,
};
use astrcode_session_projection::SessionIdentity;

use crate::{
    SessionExtensionPorts, SessionResourceStore,
    runtime_stability::{RuntimeStabilityBudget, retry_runtime_snapshot},
    session_error::SessionError,
};

pub struct SessionRuntimeServices {
    runtime_generation: Arc<ArcSwap<RuntimeGeneration>>,
    extension_ports: SessionExtensionPorts,
    session_resources: SessionResourceStore,
}

struct RuntimeGeneration {
    llm: Arc<dyn LlmProvider>,
    effective_config: Arc<EffectiveConfig>,
    context_assembler: Arc<dyn ContextAssembler>,
    extension_generation: u64,
    provider_resolver: Option<Arc<dyn ModelProviderResolver>>,
}

#[derive(Clone)]
pub(crate) struct RuntimeGenerationView {
    generation: Arc<RuntimeGeneration>,
}

impl RuntimeGenerationView {
    pub(crate) fn effective(&self) -> &EffectiveConfig {
        &self.generation.effective_config
    }

    pub(crate) fn llm(&self) -> Arc<dyn LlmProvider> {
        Arc::clone(&self.generation.llm)
    }

    pub(crate) fn llm_for_model_id(&self, _model_id: &str) -> Arc<dyn LlmProvider> {
        self.llm()
    }

    pub(crate) fn resolve_model(
        &self,
        profile_name: &str,
        model_id: &str,
    ) -> Result<(Arc<dyn LlmProvider>, ModelSelection), String> {
        if let Some(resolver) = &self.generation.provider_resolver {
            return resolver.resolve(profile_name, model_id);
        }
        let effective = self.effective();
        if model_id == effective.llm.model_id {
            return Ok((
                Arc::clone(&self.generation.llm),
                ModelSelection {
                    profile_name: profile_name.to_owned(),
                    model: model_id.to_owned(),
                    provider_kind: effective.llm.provider_kind.clone(),
                },
            ));
        }
        Err(format!(
            "model {profile_name}/{model_id} is not configured in current runtime"
        ))
    }

    pub(crate) fn resolve_session_llm(
        &self,
        identity: &SessionIdentity,
    ) -> Result<(Arc<dyn LlmProvider>, ModelSelection), String> {
        if let Some(override_ref) = &identity.model_override {
            return self.resolve_model(&override_ref.profile_name, &override_ref.model_id);
        }
        if identity.parent.is_some() {
            let effective = self.effective();
            return Ok((
                self.llm(),
                ModelSelection {
                    profile_name: String::new(),
                    model: identity.model_id.clone(),
                    provider_kind: effective.llm.provider_kind.clone(),
                },
            ));
        }
        let selection = self
            .generation
            .provider_resolver
            .as_deref()
            .and_then(ModelProviderResolver::default_selection)
            .unwrap_or_else(|| ModelSelection {
                profile_name: String::new(),
                model: self.effective().llm.model_id.clone(),
                provider_kind: self.effective().llm.provider_kind.clone(),
            });
        Ok((self.llm(), selection))
    }

    pub(crate) fn context_assembler(&self) -> &Arc<dyn ContextAssembler> {
        &self.generation.context_assembler
    }

    pub(crate) fn max_parallel_tool_calls(&self) -> usize {
        self.effective().agent.tool_max_parallel_calls.max(1)
    }
}

struct LiveLlmProvider {
    source: Arc<ArcSwap<RuntimeGeneration>>,
}

impl LiveLlmProvider {
    fn current(&self) -> Arc<dyn LlmProvider> {
        Arc::clone(&self.source.load_full().llm)
    }
}

#[async_trait::async_trait]
impl LlmProvider for LiveLlmProvider {
    async fn generate_request(
        &self,
        request: LlmRequest,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        self.current().generate_request(request).await
    }

    async fn count_input_tokens(
        &self,
        messages: Vec<Arc<LlmMessage>>,
        tools: Vec<ToolDefinition>,
    ) -> Result<ProviderInputTokenCount, LlmError> {
        self.current().count_input_tokens(messages, tools).await
    }

    fn minimum_output_tokens(&self) -> usize {
        self.current().minimum_output_tokens()
    }

    fn model_limits(&self) -> ModelLimits {
        self.current().model_limits()
    }
}

impl SessionRuntimeServices {
    /// Derives the context assembler from `effective_config.context`, matching
    /// what [`Self::publish_runtime_generation`] installs on config updates.
    pub fn new(
        llm: Arc<dyn LlmProvider>,
        effective_config: EffectiveConfig,
        extension_ports: SessionExtensionPorts,
    ) -> Self {
        let context_assembler =
            Arc::new(LlmContextAssembler::new(effective_config.context.clone()));
        Self::new_with_context_assembler(llm, effective_config, extension_ports, context_assembler)
    }

    /// Installs a caller-provided resolver for multi-profile/model resolution alongside
    /// the global default provider.
    pub fn new_with_resolver(
        llm: Arc<dyn LlmProvider>,
        effective_config: EffectiveConfig,
        extension_ports: SessionExtensionPorts,
        provider_resolver: Arc<dyn ModelProviderResolver>,
    ) -> Self {
        let context_assembler =
            Arc::new(LlmContextAssembler::new(effective_config.context.clone()));
        Self::new_inner(
            llm,
            effective_config,
            extension_ports,
            context_assembler,
            Some(provider_resolver),
        )
    }

    /// Installs a caller-provided context assembler for the initial runtime
    /// generation. Intended for test doubles: the next config publication
    /// rebuilds the assembler from the new effective config.
    pub fn new_with_context_assembler(
        llm: Arc<dyn LlmProvider>,
        effective_config: EffectiveConfig,
        extension_ports: SessionExtensionPorts,
        context_assembler: Arc<dyn ContextAssembler>,
    ) -> Self {
        Self::new_inner(
            llm,
            effective_config,
            extension_ports,
            context_assembler,
            None,
        )
    }

    fn new_inner(
        llm: Arc<dyn LlmProvider>,
        effective_config: EffectiveConfig,
        extension_ports: SessionExtensionPorts,
        context_assembler: Arc<dyn ContextAssembler>,
        provider_resolver: Option<Arc<dyn ModelProviderResolver>>,
    ) -> Self {
        let extension_generation = match extension_ports.runtime_snapshot_state() {
            RuntimeSnapshotState::Stable(generation) => generation,
            RuntimeSnapshotState::Updating => 0,
        };
        Self {
            runtime_generation: Arc::new(ArcSwap::from_pointee(RuntimeGeneration {
                llm,
                effective_config: Arc::new(effective_config),
                context_assembler,
                extension_generation,
                provider_resolver,
            })),
            extension_ports,
            session_resources: SessionResourceStore::default(),
        }
    }

    pub fn llm(&self) -> Arc<dyn LlmProvider> {
        self.pin_runtime_generation().llm()
    }

    /// 返回始终转发到当前全局默认模型 provider 的稳定句柄。
    pub fn live_llm(&self) -> Arc<dyn LlmProvider> {
        Arc::new(LiveLlmProvider {
            source: Arc::clone(&self.runtime_generation),
        })
    }

    /// 返回始终转发到当前运行代的模型解析器句柄，配置热更新后自动生效。
    pub fn live_model_resolver(&self) -> Arc<dyn ModelProviderResolver> {
        Arc::new(LiveModelProviderResolver {
            source: Arc::clone(&self.runtime_generation),
        })
    }

    /// 返回当前运行代的模型解析器，供宿主插件路由等组件读取最新配置代。
    pub fn provider_resolver(&self) -> Option<Arc<dyn ModelProviderResolver>> {
        self.runtime_generation
            .load_full()
            .provider_resolver
            .as_ref()
            .map(Arc::clone)
    }

    pub(crate) async fn pin_extension_view(&self) -> Result<TurnExtensionView, SessionError> {
        let mut stability = RuntimeStabilityBudget::new();
        loop {
            let RuntimeSnapshotState::Stable(generation) =
                self.extension_ports.runtime_snapshot_state()
            else {
                retry_runtime_snapshot(&mut stability).await?;
                continue;
            };
            let extension = self.extension_ports.turn_extension_view();
            if extension.generation() != generation
                || self.extension_ports.runtime_snapshot_state()
                    != RuntimeSnapshotState::Stable(generation)
            {
                retry_runtime_snapshot(&mut stability).await?;
                continue;
            }
            return Ok(extension);
        }
    }

    pub(crate) async fn pin_turn_generation(
        &self,
    ) -> Result<(RuntimeGenerationView, TurnExtensionView), SessionError> {
        let mut stability = RuntimeStabilityBudget::new();
        loop {
            let generation = self.runtime_generation.load_full();
            let RuntimeSnapshotState::Stable(extension_generation) =
                self.extension_ports.runtime_snapshot_state()
            else {
                retry_runtime_snapshot(&mut stability).await?;
                continue;
            };
            if generation.extension_generation != extension_generation {
                retry_runtime_snapshot(&mut stability).await?;
                continue;
            }
            let extension = self.extension_ports.turn_extension_view();
            let current_generation = self.runtime_generation.load_full();
            if extension.generation() != extension_generation
                || self.extension_ports.runtime_snapshot_state()
                    != RuntimeSnapshotState::Stable(extension_generation)
                || !Arc::ptr_eq(&generation, &current_generation)
            {
                retry_runtime_snapshot(&mut stability).await?;
                continue;
            }
            return Ok((RuntimeGenerationView { generation }, extension));
        }
    }

    pub fn read_effective(&self) -> Arc<EffectiveConfig> {
        Arc::clone(&self.runtime_generation.load_full().effective_config)
    }

    pub(crate) fn pin_runtime_generation(&self) -> RuntimeGenerationView {
        RuntimeGenerationView {
            generation: self.runtime_generation.load_full(),
        }
    }

    /// Publish a plugin failure transition without replacing configuration or providers.
    /// The extension owner serializes this with configuration publication.
    pub fn publish_extension_generation(&self, extension_generation: u64) {
        let current = self.runtime_generation.load_full();
        self.runtime_generation.store(Arc::new(RuntimeGeneration {
            llm: current.llm.clone(),
            effective_config: current.effective_config.clone(),
            context_assembler: current.context_assembler.clone(),
            extension_generation,
            provider_resolver: current.provider_resolver.clone(),
        }));
    }

    pub fn publish_runtime_generation_for_extension(
        &self,
        effective_config: EffectiveConfig,
        llm: Arc<dyn LlmProvider>,
        extension_generation: u64,
    ) {
        self.publish_runtime_generation_inner(effective_config, llm, extension_generation, None);
    }

    pub fn publish_runtime_generation_for_extension_with_resolver(
        &self,
        effective_config: EffectiveConfig,
        llm: Arc<dyn LlmProvider>,
        extension_generation: u64,
        provider_resolver: Arc<dyn ModelProviderResolver>,
    ) {
        self.publish_runtime_generation_inner(
            effective_config,
            llm,
            extension_generation,
            Some(provider_resolver),
        );
    }

    fn publish_runtime_generation_inner(
        &self,
        effective_config: EffectiveConfig,
        llm: Arc<dyn LlmProvider>,
        extension_generation: u64,
        provider_resolver: Option<Arc<dyn ModelProviderResolver>>,
    ) {
        let context_assembler =
            Arc::new(LlmContextAssembler::new(effective_config.context.clone()));
        self.runtime_generation.store(Arc::new(RuntimeGeneration {
            llm,
            effective_config: Arc::new(effective_config),
            context_assembler,
            extension_generation,
            provider_resolver,
        }));
    }

    /// 按运行代解析自由文本模型偏好（`"profile/model"` 或跨配置唯一的 `"model_id"`）。
    pub fn resolve_model_preference(
        &self,
        raw_preference: &str,
    ) -> Result<SessionModelOverride, String> {
        let generation = self.runtime_generation.load_full();
        resolve_model_preference_from_generation(&generation, raw_preference)
    }

    /// 获取 session_ops 能力引用。
    pub fn session_ops(&self) -> Option<Arc<dyn astrcode_core::tool::SessionOperations>> {
        self.extension_ports.session_operations().session_ops()
    }

    pub fn session_resources(&self) -> &SessionResourceStore {
        &self.session_resources
    }
}

fn resolve_model_preference_from_generation(
    generation: &RuntimeGeneration,
    raw_preference: &str,
) -> Result<SessionModelOverride, String> {
    if let Some(resolver) = &generation.provider_resolver {
        return resolver.resolve_preference(raw_preference);
    }
    let effective = &generation.effective_config;
    let trimmed = raw_preference.trim();
    let (requested_profile, requested_model) = match trimmed.split_once('/') {
        Some((profile, model)) => (Some(profile.trim()), model.trim()),
        None => (None, trimmed),
    };
    let default_model = effective.llm.model_id.as_str();
    if !requested_model.is_empty() && requested_model == default_model {
        return Ok(SessionModelOverride {
            profile_name: requested_profile.unwrap_or_default().to_owned(),
            model_id: requested_model.to_owned(),
        });
    }
    Err(format!(
        "unknown model_preference {raw_preference:?}; available model: {default_model}"
    ))
}

struct LiveModelProviderResolver {
    source: Arc<ArcSwap<RuntimeGeneration>>,
}

impl ModelProviderResolver for LiveModelProviderResolver {
    fn resolve(
        &self,
        profile_name: &str,
        model_id: &str,
    ) -> Result<(Arc<dyn LlmProvider>, ModelSelection), String> {
        let view = RuntimeGenerationView {
            generation: self.source.load_full(),
        };
        view.resolve_model(profile_name, model_id)
    }

    fn resolve_preference(&self, raw_preference: &str) -> Result<SessionModelOverride, String> {
        let generation = self.source.load_full();
        resolve_model_preference_from_generation(&generation, raw_preference)
    }

    fn default_selection(&self) -> Option<ModelSelection> {
        let generation = self.source.load_full();
        generation
            .provider_resolver
            .as_deref()
            .and_then(ModelProviderResolver::default_selection)
            .or_else(|| {
                (!generation.effective_config.llm.model_id.is_empty()).then(|| ModelSelection {
                    profile_name: String::new(),
                    model: generation.effective_config.llm.model_id.clone(),
                    provider_kind: generation.effective_config.llm.provider_kind.clone(),
                })
            })
    }

    fn list_models(&self) -> Vec<ConfiguredModelInfo> {
        let generation = self.source.load_full();
        if let Some(resolver) = &generation.provider_resolver {
            return resolver.list_models();
        }
        let llm = &generation.effective_config.llm;
        if llm.model_id.is_empty() {
            Vec::new()
        } else {
            vec![ConfiguredModelInfo {
                profile_name: String::new(),
                model_id: llm.model_id.clone(),
                provider_kind: llm.provider_kind.clone(),
            }]
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        time::Duration,
    };

    use astrcode_context::ContextAssembler;
    use astrcode_core::{
        config::ContextSettings,
        llm::{LlmError, LlmEvent, LlmProvider, LlmRequest, ModelLimits, testing::NeverLlm},
        runtime_ports::{
            NoopRuntimePorts, RuntimeSnapshotProvider, SessionOperationsProvider,
            TurnExtensionView, TurnExtensionViewProvider,
        },
    };
    use tokio::sync::mpsc;

    use super::*;
    use crate::test_support::{NoopContextAssembler, test_effective_config};

    struct TaggedLlm {
        max_input_tokens: usize,
    }

    struct StabilizingRuntime {
        updating: AtomicBool,
        generation: AtomicU64,
        view_calls: AtomicUsize,
    }

    impl RuntimeSnapshotProvider for StabilizingRuntime {
        fn runtime_snapshot_state(&self) -> RuntimeSnapshotState {
            if self.updating.load(Ordering::Acquire) {
                RuntimeSnapshotState::Updating
            } else {
                RuntimeSnapshotState::Stable(self.generation.load(Ordering::Acquire))
            }
        }
    }

    impl TurnExtensionViewProvider for StabilizingRuntime {
        fn turn_extension_view(&self) -> TurnExtensionView {
            let generation = self.generation.load(Ordering::Acquire);
            if self.view_calls.fetch_add(1, Ordering::AcqRel) == 0 {
                self.generation.store(generation + 1, Ordering::Release);
            }
            let noop = Arc::new(NoopRuntimePorts);
            TurnExtensionView::new(generation, noop.clone(), noop.clone(), noop)
        }
    }

    impl SessionOperationsProvider for StabilizingRuntime {}

    struct CoordinatedRuntime {
        updating: AtomicBool,
        generation: AtomicU64,
    }

    impl RuntimeSnapshotProvider for CoordinatedRuntime {
        fn runtime_snapshot_state(&self) -> RuntimeSnapshotState {
            if self.updating.load(Ordering::Acquire) {
                RuntimeSnapshotState::Updating
            } else {
                RuntimeSnapshotState::Stable(self.generation.load(Ordering::Acquire))
            }
        }
    }

    impl TurnExtensionViewProvider for CoordinatedRuntime {
        fn turn_extension_view(&self) -> TurnExtensionView {
            let noop = Arc::new(NoopRuntimePorts);
            TurnExtensionView::new(
                self.generation.load(Ordering::Acquire),
                noop.clone(),
                noop.clone(),
                noop,
            )
        }
    }

    impl SessionOperationsProvider for CoordinatedRuntime {}

    #[async_trait::async_trait]
    impl LlmProvider for TaggedLlm {
        async fn generate_request(
            &self,
            _request: LlmRequest,
        ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
            unreachable!("live provider test only reads model limits")
        }

        fn model_limits(&self) -> ModelLimits {
            ModelLimits {
                max_input_tokens: self.max_input_tokens,
                max_output_tokens: 1024,
            }
        }
    }

    #[tokio::test]
    async fn accepts_custom_context_assembler() {
        let llm: Arc<dyn LlmProvider> = Arc::new(NeverLlm::new("test does not call the LLM"));
        let context = ContextSettings {
            auto_compact_enabled: false,
            ..ContextSettings::default()
        };
        let context_assembler: Arc<dyn ContextAssembler> =
            Arc::new(NoopContextAssembler::new(context.clone()));

        let services = SessionRuntimeServices::new_with_context_assembler(
            llm,
            test_effective_config(context),
            SessionExtensionPorts::default(),
            Arc::clone(&context_assembler),
        );

        let runtime_generation = services.pin_runtime_generation();
        let active_context = runtime_generation.context_assembler();
        assert!(!active_context.auto_compact_enabled());
    }

    #[tokio::test]
    async fn turn_view_waits_for_stability_and_rechecks_generation() {
        let extension_runtime = Arc::new(StabilizingRuntime {
            updating: AtomicBool::new(true),
            generation: AtomicU64::new(1),
            view_calls: AtomicUsize::new(0),
        });
        let llm: Arc<dyn LlmProvider> = Arc::new(NeverLlm::new("test does not call the LLM"));
        let context = ContextSettings::default();
        let services = SessionRuntimeServices::new_with_context_assembler(
            llm,
            test_effective_config(context.clone()),
            SessionExtensionPorts::from_adapter(Arc::clone(&extension_runtime)),
            Arc::new(NoopContextAssembler::new(context)),
        );
        let runtime_for_update = Arc::clone(&extension_runtime);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            runtime_for_update.updating.store(false, Ordering::Release);
        });

        let view = services.pin_extension_view().await.unwrap();

        assert_eq!(view.generation(), 2);
        assert_eq!(extension_runtime.view_calls.load(Ordering::Acquire), 2);
    }

    #[tokio::test]
    async fn turn_pin_never_mixes_core_and_extension_publication_epochs() {
        let extension_runtime = Arc::new(CoordinatedRuntime {
            updating: AtomicBool::new(false),
            generation: AtomicU64::new(1),
        });
        let context = ContextSettings::default();
        let mut old_effective = test_effective_config(context.clone());
        old_effective.llm.model_id = "old-main".into();
        let services = Arc::new(SessionRuntimeServices::new_with_context_assembler(
            Arc::new(TaggedLlm {
                max_input_tokens: 1,
            }),
            old_effective,
            SessionExtensionPorts::from_adapter(Arc::clone(&extension_runtime)),
            Arc::new(NoopContextAssembler::new(context.clone())),
        ));

        extension_runtime.updating.store(true, Ordering::Release);
        let publisher_services = Arc::clone(&services);
        let publisher_runtime = Arc::clone(&extension_runtime);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            let mut effective = test_effective_config(context);
            effective.llm.model_id = "new-main".into();
            publisher_services.publish_runtime_generation_for_extension(
                effective,
                Arc::new(TaggedLlm {
                    max_input_tokens: 3,
                }),
                2,
            );
            publisher_runtime.generation.store(2, Ordering::Release);
            publisher_runtime.updating.store(false, Ordering::Release);
        });

        let (core, extension) = services.pin_turn_generation().await.unwrap();

        assert_eq!(core.effective().llm.model_id, "new-main");
        assert_eq!(core.llm().model_limits().max_input_tokens, 3);
        assert_eq!(extension.generation(), 2);
    }

    #[test]
    fn runtime_generation_is_pinned_per_turn_and_live_handles_follow_publication() {
        let context = ContextSettings {
            compact_threshold_percent: 40.0,
            ..ContextSettings::default()
        };
        let mut effective = test_effective_config(context.clone());
        effective.llm.model_id = "old-main".into();
        let services = SessionRuntimeServices::new(
            Arc::new(TaggedLlm {
                max_input_tokens: 1,
            }),
            effective,
            SessionExtensionPorts::default(),
        );
        let live_main = services.live_llm();
        let old_generation = services.pin_runtime_generation();

        assert_eq!(live_main.model_limits().max_input_tokens, 1);
        assert_eq!(old_generation.effective().llm.model_id, "old-main");
        assert_eq!(
            old_generation
                .context_assembler()
                .settings()
                .compact_threshold_percent,
            40.0
        );

        let new_context = ContextSettings {
            compact_threshold_percent: 80.0,
            ..ContextSettings::default()
        };
        let mut new_effective = test_effective_config(new_context.clone());
        new_effective.llm.model_id = "new-main".into();
        let extension_generation = services.runtime_generation.load_full().extension_generation;
        services.publish_runtime_generation_for_extension(
            new_effective,
            Arc::new(TaggedLlm {
                max_input_tokens: 3,
            }),
            extension_generation,
        );
        let new_generation = services.pin_runtime_generation();

        assert_eq!(live_main.model_limits().max_input_tokens, 3);
        assert_eq!(old_generation.effective().llm.model_id, "old-main");
        assert_eq!(
            old_generation
                .context_assembler()
                .settings()
                .compact_threshold_percent,
            40.0
        );
        assert_eq!(new_generation.effective().llm.model_id, "new-main");
        assert_eq!(
            new_generation
                .context_assembler()
                .settings()
                .compact_threshold_percent,
            80.0
        );
    }
}
