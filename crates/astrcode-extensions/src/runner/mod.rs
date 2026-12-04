//! 扩展运行器 — 将生命周期事件分发到已注册的扩展。

use std::{
    collections::BTreeMap,
    panic::AssertUnwindSafe,
    sync::{
        Arc, RwLock as StdRwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use arc_swap::ArcSwap;
use astrcode_core::{
    event::{EventPayload, EventSender},
    runtime_ports::{
        PromptContributor, ProviderRequestAcknowledgements, ProviderRequestPreparation,
        RuntimePortError, RuntimeSnapshotProvider, RuntimeSnapshotState, SessionOperationsProvider,
        ToolCatalogProvider, TurnExtensionView as RuntimeTurnExtensionView,
        TurnExtensionViewProvider, TurnHooks,
    },
    tool::SessionOperations,
};
use astrcode_extension_sdk::extension::{
    internal::{
        RuntimeContinueAfterStopContext, RuntimeHookCallContext, RuntimeLifecycleContext,
        RuntimePostCompactContext, RuntimePostToolUseContext, RuntimePreCompactContext,
        RuntimePreToolUseContext, RuntimePromptBuildContext, RuntimeProviderContext,
        RuntimeProviderRequestErrorContext, RuntimeProviderSettlementContext,
        RuntimeUserMessageEnvelopeContext, activate_extension_tasks, append_provider_messages,
        append_user_message_text, author_hook_context, author_provider_settlement_context,
        extension_config, extension_start_context, narrow_provider_tools, replace_post_tool_result,
        replace_pre_tool_input, replace_provider_messages, replace_provider_tools,
        replace_user_message_text, retain_call_cancellation, set_provider_max_output_tokens,
        suspended_extension_tasks,
    },
    *,
};
use futures_util::FutureExt;
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard, RwLock, mpsc};

mod commands;
mod custom_event_control;
mod custom_event_delivery;
mod dependency;
mod diagnostics;
mod failure;
pub use dependency::ServiceBlockReason;
mod host_invoker;
mod http;
mod index;
mod manifest;
mod registration;
mod retirement;
pub(crate) mod service;
mod snapshot;
mod supervisor;
mod tool_adapter;
mod tool_catalog_cache;

use commands::CommandSurfaceCache;
pub use commands::{ResolvedCommandSurface, ResolvedSlashCommand, ShadowedSlashCommand};
pub use custom_event_control::{
    CustomEventConsumerAction, CustomEventConsumerControlError, CustomEventConsumerStatus,
};
use custom_event_delivery::CustomEventBroker;
pub use custom_event_delivery::CustomEventSession;
use diagnostics::{
    ExtensionDiagnosticStage as DiagnosticStage, ExtensionStageOutcome as StageOutcome,
};
pub use diagnostics::{ExtensionDiagnostics, ExtensionStageDiagnostics, ExtensionStageStatus};
pub(crate) use host_invoker::transport_invoke_context;
use host_invoker::{ExtensionCallContextFactory, ExtensionCallContextInput};
pub use http::ExtensionHttpDispatchResult;
use http::GenerationPublicHttpDispatcher;
use index::{
    ExtensionGenerationEntry, HandlerIndex, build_handler_index, log_handler_dispatch_order,
};
use manifest::ResolvedExtensionManifest;
use registration::validate_registration_conflicts;
use retirement::{
    ExtensionPublicationLease, PendingRegistrationResources, RetirementSupervisor, RetirementTicket,
};
pub use snapshot::{
    ExtensionDeclarationSnapshot, ExtensionRegistrySnapshot, ExtensionRuntimeState,
};
use supervisor::ExtensionSupervisor;

use crate::host_router::{ExtensionGenerationGate, ExtensionInstanceId};

/// 管理扩展生命周期、运行态发布与 hook 分发。
///
/// 强制执行 HookMode 语义：
/// - 工具参数变换与 PreToolUse 准入始终同步执行，并由独立注册类型约束返回值
/// - Blocking: 同步执行，可返回阻断或替换结果
/// - NonBlocking: 以即发即弃方式派生任务，使用快照上下文
/// - Advisory: 结果仅记录日志，不强制执行
///
/// 锁顺序为来源协调、单扩展操作门、注册表生命周期锁；已发布索引只在持有扩展列表
/// 写锁时重建。
pub struct ExtensionRunner {
    coordination: LifecycleCoordination,
    registry: RuntimeRegistry,
    bindings: parking_lot::RwLock<HostBindings>,
    diagnostics: Arc<parking_lot::RwLock<BTreeMap<String, ExtensionDiagnostics>>>,
    /// 宿主等待扩展控制面操作和同步 hook 的统一超时。
    operation_timeout: Duration,
    retirements: RetirementSupervisor,
    failure_observers: parking_lot::Mutex<tokio::task::JoinSet<()>>,
    custom_events: CustomEventBroker,
    shutting_down: AtomicBool,
    command_surface_cache: CommandSurfaceCache,
}

/// Immutable registration and handler view for one extension-runtime generation.
#[derive(Clone)]
pub(crate) struct ExtensionView {
    generation: u64,
    index: Arc<HandlerIndex>,
    diagnostics: Arc<parking_lot::RwLock<BTreeMap<String, ExtensionDiagnostics>>>,
    operation_timeout: Duration,
    call_context_factory: ExtensionCallContextFactory,
}

/// Keybinding and status declarations captured from one stable runtime generation.
#[derive(Clone)]
pub struct ExtensionUiContributions {
    pub keybindings: Vec<Keybinding>,
    pub status_items: Vec<StatusItem>,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid configuration for extension {extension_id}: {source}")]
pub struct ExtensionConfigValidationError {
    extension_id: String,
    #[source]
    source: Box<ExtensionError>,
}

impl ExtensionConfigValidationError {
    pub fn new(extension_id: impl Into<String>, source: ExtensionError) -> Self {
        Self {
            extension_id: extension_id.into(),
            source: Box::new(source),
        }
    }
}

struct LifecycleCoordination {
    /// 串行化全局注册表生命周期变更。
    registry: AsyncMutex<()>,
    /// 串行化来源发现与增量协调，避免并发 reload 基于过期快照互相覆盖。
    source_reconcile: Arc<AsyncMutex<()>>,
    /// 让并发 shutdown 调用共享同一条终止屏障。
    shutdown: AsyncMutex<()>,
}

struct RuntimeRegistry {
    blocked: parking_lot::RwLock<Vec<ExtensionDeclarationSnapshot>>,
    /// 已发布的扩展实例、清单与生命周期资源。
    extensions: RwLock<Vec<HostedExtension>>,
    /// 最后一个完成激活的 handler 索引。
    index: ArcSwap<HandlerIndex>,
    publication: parking_lot::Mutex<RuntimePublication>,
    publication_stable: Notify,
}

struct HostBindings {
    runtime_change_publisher: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    /// 会话原子操作能力（在 bind_session_ops() 调用前为 None）。
    session_ops: Arc<StdRwLock<Option<Arc<dyn SessionOperations>>>>,
    /// 扩展 `start()` 阶段取得的进程级事件通道。
    startup_event_tx: Option<EventSender>,
    /// 进程内 SDK host 与磁盘扩展共同使用的能力路由。
    host_router: Arc<crate::host_router::HostRouter>,
}

/// Builder for configuring host bindings before constructing an [`ExtensionRunner`].
pub struct ExtensionRunnerBuilder {
    operation_timeout: Duration,
    host_router: Option<Arc<crate::host_router::HostRouter>>,
}

impl ExtensionRunnerBuilder {
    pub fn with_host_router(mut self, router: Arc<crate::host_router::HostRouter>) -> Self {
        self.host_router = Some(router);
        self
    }

    pub fn build(self) -> ExtensionRunner {
        let host_router = self.host_router.unwrap_or_else(|| {
            Arc::new(crate::host_router::HostRouter::from_backends(
                crate::host_router::HostBackends::default(),
            ))
        });
        ExtensionRunner {
            coordination: LifecycleCoordination {
                registry: AsyncMutex::new(()),
                source_reconcile: Arc::new(AsyncMutex::new(())),
                shutdown: AsyncMutex::new(()),
            },
            registry: RuntimeRegistry {
                blocked: parking_lot::RwLock::new(Vec::new()),
                extensions: RwLock::new(Vec::new()),
                index: ArcSwap::from_pointee(HandlerIndex::default()),
                publication: parking_lot::Mutex::new(RuntimePublication::default()),
                publication_stable: Notify::new(),
            },
            bindings: parking_lot::RwLock::new(HostBindings {
                runtime_change_publisher: None,
                session_ops: Arc::new(StdRwLock::new(None)),
                startup_event_tx: None,
                host_router,
            }),
            diagnostics: Arc::new(parking_lot::RwLock::new(BTreeMap::new())),
            operation_timeout: self.operation_timeout,
            retirements: RetirementSupervisor::new(),
            failure_observers: parking_lot::Mutex::new(tokio::task::JoinSet::new()),
            custom_events: CustomEventBroker::default(),
            shutting_down: AtomicBool::new(false),
            command_surface_cache: CommandSurfaceCache::default(),
        }
    }
}

#[derive(Default)]
struct RuntimePublication {
    generation: u64,
    active_writers: usize,
    /// 已写入 `index`、等待最后一个 writer 退出后提交的 generation。
    pending_generation: Option<u64>,
}

impl RuntimePublication {
    fn is_stable_generation(&self, generation: u64) -> bool {
        self.active_writers == 0 && self.generation == generation
    }
}

struct RuntimePublicationGuard<'a> {
    publication: &'a parking_lot::Mutex<RuntimePublication>,
    publication_stable: &'a Notify,
}

impl<'a> RuntimePublicationGuard<'a> {
    fn begin(
        publication: &'a parking_lot::Mutex<RuntimePublication>,
        publication_stable: &'a Notify,
    ) -> Self {
        let mut state = publication.lock();
        state.active_writers = state.active_writers.saturating_add(1);
        Self {
            publication,
            publication_stable,
        }
    }
}

impl Drop for RuntimePublicationGuard<'_> {
    fn drop(&mut self) {
        let became_stable = {
            let mut state = self.publication.lock();
            if state.active_writers == 0 {
                tracing::error!("runtime publication guard dropped without an active writer");
                return;
            }
            state.active_writers -= 1;
            if state.active_writers != 0 {
                false
            } else {
                if let Some(generation) = state.pending_generation.take() {
                    state.generation = generation;
                }
                true
            }
        };
        if became_stable {
            self.publication_stable.notify_waiters();
        }
    }
}

struct HostedExtension {
    extension: Arc<dyn Extension>,
    manifest: ResolvedExtensionManifest,
    origin: ExtensionOrigin,
    instance_id: ExtensionInstanceId,
    tasks: ExtensionTasks,
    /// 串行化同一扩展实例的生命周期操作，不阻塞其他扩展。
    operation_gate: Arc<AsyncMutex<()>>,
    supervisor: ExtensionSupervisor,
    publication_lease: Arc<ExtensionPublicationLease>,
    generation_gate: ExtensionGenerationGate,
    public_http_dispatcher: Arc<GenerationPublicHttpDispatcher>,
    service_dispatcher: Arc<service::ServiceDispatcher>,
}

enum ExtensionOrigin {
    #[cfg(any(test, feature = "testing"))]
    Direct,
    Source {
        key: String,
        fingerprint: String,
    },
}

pub(crate) struct RegisteredSourceExtension {
    pub(crate) id: String,
    pub(crate) key: String,
    pub(crate) fingerprint: String,
}

pub(crate) enum SourceGenerationEntry {
    Retain {
        id: String,
        key: String,
        fingerprint: String,
    },
    Start {
        extension: Arc<dyn Extension>,
        key: String,
        fingerprint: String,
        config: serde_json::Value,
    },
}

struct PreparedSourceExtension {
    hosted: HostedExtension,
    operation_guard: OwnedMutexGuard<()>,
}

enum PreparedSourceEntry {
    Retain {
        id: String,
        key: String,
        fingerprint: String,
    },
    Start(Box<PreparedSourceExtension>),
}

struct ResolvedSourceExtension {
    extension: Arc<dyn Extension>,
    manifest: ResolvedExtensionManifest,
    key: String,
    fingerprint: String,
    config: serde_json::Value,
}

enum ResolvedSourceEntry {
    Retain {
        id: String,
        key: String,
        fingerprint: String,
    },
    Start(Box<ResolvedSourceExtension>),
}

impl ResolvedSourceEntry {
    fn id(&self) -> &str {
        match self {
            Self::Retain { id, .. } => id,
            Self::Start(candidate) => candidate.manifest.id(),
        }
    }
}

pub struct PreparedExtensionGeneration {
    index: Arc<HandlerIndex>,
    blocked: Vec<ExtensionDeclarationSnapshot>,
    runner: Arc<ExtensionRunner>,
    _source_transaction: Option<OwnedMutexGuard<()>>,
    entries: Vec<PreparedSourceEntry>,
    retiring_gates: Vec<Arc<AsyncMutex<()>>>,
    changed: bool,
}

#[cfg(any(test, feature = "testing"))]
enum RegistrationPublication {
    Published(ExtensionTasks),
    Skipped,
    StartupFailed {
        extension_id: String,
        error: ExtensionError,
        retirement: RetirementTicket,
    },
}

impl PreparedExtensionGeneration {
    pub async fn commit_with(mut self, publish: impl FnOnce(u64)) {
        if !self.changed {
            self.entries.clear();
            let generation = self.runner.registry.publication.lock().generation;
            publish(generation);
            self._source_transaction.take();
            return;
        }

        let runner = Arc::clone(&self.runner);
        let retained = self
            .entries
            .iter()
            .filter_map(|entry| match entry {
                PreparedSourceEntry::Retain {
                    id,
                    key,
                    fingerprint,
                } => Some((id.clone(), key.clone(), fingerprint.clone())),
                PreparedSourceEntry::Start(_) => None,
            })
            .collect::<std::collections::HashSet<_>>();
        let mut retiring_operation_guards = Vec::with_capacity(self.retiring_gates.len());
        for gate in &self.retiring_gates {
            retiring_operation_guards.push(Arc::clone(gate).lock_owned().await);
        }
        let lifecycle = runner.coordination.registry.lock().await;
        let mut active = runner.registry.extensions.write().await;
        let entries = std::mem::take(&mut self.entries);
        let mut previous = std::mem::take(&mut *active);
        let mut next = previous
            .extract_if(.., |hosted| match &hosted.origin {
                #[cfg(any(test, feature = "testing"))]
                ExtensionOrigin::Direct => true,
                ExtensionOrigin::Source { key, fingerprint } => retained.contains(&(
                    hosted.manifest.id().to_owned(),
                    key.clone(),
                    fingerprint.clone(),
                )),
            })
            .collect::<Vec<_>>();
        let mut fresh_operation_guards = Vec::new();
        let desired_ids = entries
            .iter()
            .map(|entry| match entry {
                PreparedSourceEntry::Retain { id, .. } => id.clone(),
                PreparedSourceEntry::Start(prepared) => prepared.hosted.manifest.id().to_owned(),
            })
            .collect::<std::collections::HashSet<_>>();

        for entry in entries {
            match entry {
                PreparedSourceEntry::Retain { .. } => {},
                PreparedSourceEntry::Start(prepared) => {
                    let PreparedSourceExtension {
                        hosted,
                        operation_guard,
                    } = *prepared;
                    fresh_operation_guards.push(operation_guard);
                    next.push(hosted);
                },
            }
        }

        let publication = RuntimePublicationGuard::begin(
            &runner.registry.publication,
            &runner.registry.publication_stable,
        );
        let index = Arc::clone(&self.index);
        log_handler_dispatch_order(&index);
        let generation = index.generation;
        runner.registry.publication.lock().pending_generation = Some(generation);
        for hosted in &next {
            hosted.public_http_dispatcher.bind(&index);
            hosted.supervisor.mark_ready(generation);
        }
        *active = next;
        for blocked in &mut self.blocked {
            blocked.generation = generation;
        }
        *runner.registry.blocked.write() = std::mem::take(&mut self.blocked);
        publish(generation);
        for hosted in active.iter() {
            hosted.generation_gate.activate();
        }
        // Retained background clients keep the old published view until the replacement is
        // callable.
        let previous_index = runner.registry.index.swap(Arc::clone(&index));
        for hosted in active.iter() {
            hosted.service_dispatcher.bind(&index);
        }
        drop(previous_index);
        for hosted in active.iter() {
            activate_extension_tasks(&hosted.tasks);
        }
        drop(fresh_operation_guards);
        drop(active);
        drop(lifecycle);
        drop(publication);

        let old_plan = dependency::DependencyPlan::analyze(
            &previous
                .iter()
                .map(|h| h.manifest.service_declaration())
                .collect::<Vec<_>>(),
        );
        let old_gates = previous
            .iter()
            .map(|h| (h.manifest.id().to_owned(), h.operation_gate.clone()))
            .collect::<std::collections::BTreeMap<_, _>>();
        for (hosted, operation_guard) in previous.into_iter().zip(retiring_operation_guards) {
            let reason = if desired_ids.contains(hosted.manifest.id()) {
                StopReason::Reload
            } else {
                StopReason::Disabled
            };
            let dependent_gates = old_plan
                .affected([hosted.manifest.id().to_owned()])
                .into_iter()
                .filter(|id| id != hosted.manifest.id())
                .filter_map(|id| old_gates.get(&id).cloned())
                .collect();
            runner.retirements.retire_replaced(
                hosted,
                reason,
                runner.operation_timeout,
                operation_guard,
                runner.host_router(),
                dependent_gates,
            );
        }
        self._source_transaction.take();
    }

    pub async fn abort(mut self) {
        self.index = Arc::default();
        let prepared = self
            .entries
            .drain(..)
            .filter_map(|entry| match entry {
                PreparedSourceEntry::Retain { .. } => None,
                PreparedSourceEntry::Start(prepared) => Some(*prepared),
            })
            .collect();
        self.runner.abort_prepared_source_extensions(prepared).await;
        self._source_transaction.take();
    }
}

impl Drop for PreparedExtensionGeneration {
    fn drop(&mut self) {
        let entries = std::mem::take(&mut self.entries);
        for entry in entries {
            let PreparedSourceEntry::Start(prepared) = entry else {
                continue;
            };
            let PreparedSourceExtension {
                hosted,
                operation_guard,
            } = *prepared;
            self.runner.retirements.retire(
                hosted,
                StopReason::StartupFailed,
                self.runner.operation_timeout,
                operation_guard,
                self.runner.host_router(),
            );
        }
    }
}

impl ExtensionRunner {
    /// 创建新的扩展运行器。
    pub fn new(operation_timeout: Duration) -> Self {
        Self::builder(operation_timeout).build()
    }

    /// 创建配置好宿主绑定的扩展运行器构建器。
    pub fn builder(operation_timeout: Duration) -> ExtensionRunnerBuilder {
        ExtensionRunnerBuilder {
            operation_timeout,
            host_router: None,
        }
    }

    /// 注册一个扩展。
    #[cfg(any(test, feature = "testing"))]
    pub async fn register(&self, ext: Arc<dyn Extension>) -> Result<bool, ExtensionError> {
        self.register_with_startup_working_dir(ext, None).await
    }

    /// 注册扩展，并向 `start()` 传递宿主启动时已知的项目目录。
    #[cfg(any(test, feature = "testing"))]
    async fn register_with_startup_working_dir(
        &self,
        ext: Arc<dyn Extension>,
        startup_working_dir: Option<&str>,
    ) -> Result<bool, ExtensionError> {
        let _source_transaction = self.coordination.source_reconcile.lock().await;
        let manifest = ext.manifest();
        let (operation_gate, operation_guard) =
            self.lock_registration_operation(manifest.id()).await;
        let publication = {
            let _lifecycle = self.coordination.registry.lock().await;
            self.publish_registration_locked(
                ext,
                manifest,
                operation_gate,
                operation_guard,
                startup_working_dir,
            )
            .await
        }?;
        let Some(_tasks) = self.finish_registration(publication).await? else {
            return Ok(false);
        };
        Ok(true)
    }

    #[cfg(any(test, feature = "testing"))]
    async fn publish_registration_locked(
        &self,
        ext: Arc<dyn Extension>,
        manifest: ExtensionManifest,
        operation_gate: Arc<AsyncMutex<()>>,
        operation_guard: OwnedMutexGuard<()>,
        startup_working_dir: Option<&str>,
    ) -> Result<RegistrationPublication, ExtensionError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(ExtensionError::Internal(
                "extension runner is shutting down".into(),
            ));
        }
        let id = manifest.id().to_owned();
        let capabilities = manifest.capabilities().to_vec();

        if self
            .registry
            .extensions
            .read()
            .await
            .iter()
            .any(|hosted| hosted.manifest.id() == id)
        {
            tracing::warn!(extension_id = %id, "extension already registered, skipping duplicate");
            self.record_stage_result(
                &id,
                DiagnosticStage::Register,
                Some(Duration::ZERO),
                StageOutcome::Skipped,
            );
            return Ok(RegistrationPublication::Skipped);
        }

        // register() 只收集声明；start() 才进入运行态。
        self.record_stage_running(&id, DiagnosticStage::Register);
        let register_started = std::time::Instant::now();
        let mut reg = Registrar::new();
        ext.register(&mut reg);
        let (manifest, registrations) = match reg.finish(manifest) {
            Ok(resolved) => resolved,
            Err(error) => {
                let error = ExtensionError::from(error);
                self.record_stage_result(
                    &id,
                    DiagnosticStage::Register,
                    Some(register_started.elapsed()),
                    StageOutcome::Failed(error.to_string()),
                );
                return Err(error);
            },
        };
        let conflict = {
            let extensions = self.registry.extensions.read().await;
            let existing_manifests = extensions
                .iter()
                .map(|hosted| &hosted.manifest)
                .collect::<Vec<_>>();
            validate_registration_conflicts(&id, &registrations, &existing_manifests)
        };
        if let Err(error) = conflict {
            self.record_stage_result(
                &id,
                DiagnosticStage::Register,
                Some(register_started.elapsed()),
                StageOutcome::Failed(error.to_string()),
            );
            return Err(error);
        }
        self.record_stage_result(
            &id,
            DiagnosticStage::Register,
            Some(register_started.elapsed()),
            StageOutcome::Succeeded,
        );

        let tasks = suspended_extension_tasks(id.clone());
        let ext_config = serde_json::Value::Null;
        let runtime_config = extension_config(&id, ext_config.clone());
        let generation_gate = ExtensionGenerationGate::candidate();
        let public_http_dispatcher = GenerationPublicHttpDispatcher::for_candidate(self);
        let service_dispatcher = service::ServiceDispatcher::candidate(
            self.extension_call_context_factory(),
            self.operation_timeout,
        );
        let instance_id = ExtensionInstanceId::new();

        self.record_stage_running(&id, DiagnosticStage::Start);
        let start_started = std::time::Instant::now();
        if let Err(error) = ext.validate_config(&runtime_config) {
            self.record_stage_result(
                &id,
                DiagnosticStage::Start,
                Some(start_started.elapsed()),
                StageOutcome::Failed(error.to_string()),
            );
            return Err(error);
        }

        let startup_event_tx = self.bindings.read().startup_event_tx.clone();
        let call = retain_call_cancellation(
            self.extension_call_context_factory()
                .make_extension_call_context(
                    &id,
                    instance_id,
                    &capabilities,
                    registrations.custom_event_declarations(),
                    tasks.clone(),
                    ExtensionCallContextInput {
                        working_dir: startup_working_dir.map(std::path::PathBuf::from),
                        event_tx: startup_event_tx,
                        generation_gate: generation_gate.clone(),
                        public_http_dispatcher: Some(public_http_dispatcher.clone()),
                        service_dispatcher: Some(service_dispatcher.clone()),
                        external_transport: ext.uses_external_transport(),
                        ..ExtensionCallContextInput::unscoped(tasks.cancellation())
                    },
                ),
        );
        let ctx = extension_start_context(
            call,
            tasks.clone(),
            runtime_config,
            startup_working_dir.map(std::path::PathBuf::from),
        );
        let pending_registration = self.retirements.pending_registration(
            PendingRegistrationResources {
                extension_id: id.clone(),
                instance_id,
                extension: Arc::clone(&ext),
                tasks: tasks.clone(),
                generation_gate: generation_gate.clone(),
                host_router: self.host_router(),
            },
            operation_guard,
            self.operation_timeout,
        );
        let start_result = self.run_with_timeout(ext.start(ctx)).await;
        if let Err(error) = start_result {
            self.record_stage_result(
                &id,
                DiagnosticStage::Start,
                Some(start_started.elapsed()),
                StageOutcome::Failed(error.to_string()),
            );
            let retirement = match pending_registration.retire() {
                Ok(retirement) => retirement,
                Err(rollback_error) => {
                    tracing::warn!(
                        extension_id = %id,
                        error = %rollback_error,
                        "extension startup rollback handoff failed"
                    );
                    return Err(error);
                },
            };
            return Ok(RegistrationPublication::StartupFailed {
                extension_id: id,
                error,
                retirement,
            });
        }
        self.record_stage_result(
            &id,
            DiagnosticStage::Start,
            Some(start_started.elapsed()),
            StageOutcome::Succeeded,
        );
        let operation_guard = pending_registration
            .disarm()
            .map_err(|error| ExtensionError::Internal(error.to_string()))?;

        let supervisor = ExtensionSupervisor::spawn(id.clone());
        {
            let mut extensions = self.registry.extensions.write().await;
            extensions.push(HostedExtension {
                extension: ext,
                manifest: ResolvedExtensionManifest {
                    author: manifest,
                    registrations,
                },
                origin: ExtensionOrigin::Direct,
                instance_id,
                tasks: tasks.clone(),
                operation_gate,
                supervisor,
                publication_lease: ExtensionPublicationLease::new(),
                generation_gate: generation_gate.clone(),
                public_http_dispatcher,
                service_dispatcher,
            });
            self.rebuild_index_before_stable(&extensions, |_| {
                generation_gate.activate();
                activate_extension_tasks(&tasks);
            });
        }
        drop(operation_guard);
        Ok(RegistrationPublication::Published(tasks))
    }

    #[cfg(any(test, feature = "testing"))]
    async fn finish_registration(
        &self,
        publication: RegistrationPublication,
    ) -> Result<Option<ExtensionTasks>, ExtensionError> {
        match publication {
            RegistrationPublication::Published(tasks) => Ok(Some(tasks)),
            RegistrationPublication::Skipped => Ok(None),
            RegistrationPublication::StartupFailed {
                extension_id,
                error,
                retirement,
            } => {
                if let Err(rollback_error) = retirement.wait().await {
                    tracing::warn!(
                        %extension_id,
                        error = %rollback_error,
                        "extension startup rollback failed"
                    );
                }
                Err(error)
            },
        }
    }

    #[cfg(any(test, feature = "testing"))]
    async fn lock_registration_operation(
        &self,
        extension_id: &str,
    ) -> (Arc<AsyncMutex<()>>, OwnedMutexGuard<()>) {
        let operation_gate = self.retirements.operation_gate(extension_id);
        let operation_guard = Arc::clone(&operation_gate).lock_owned().await;
        // A completed stop failure belongs to the retirement waiter or shutdown report; crossing
        // this barrier must not reclassify it as a failure of the replacement registration.
        (operation_gate, operation_guard)
    }

    /// 注销一个扩展，并重建分发表。
    ///
    /// 返回是否从当前分发表移除了该扩展。generation gate 会先关闭并排空调用，
    /// 停止失败会记录日志，并由等待该退休结果的调用方或 [`Self::shutdown`] 汇总。
    #[cfg(test)]
    async fn unregister(
        &self,
        extension_id: &str,
        reason: StopReason,
    ) -> Result<bool, ExtensionError> {
        let _source_transaction = self.coordination.source_reconcile.lock().await;
        let removed = self
            .unregister_with_retirement(extension_id, reason)
            .await?
            .is_some();
        Ok(removed)
    }

    pub(crate) async fn unregister_with_retirement(
        &self,
        extension_id: &str,
        reason: StopReason,
    ) -> Result<Option<RetirementTicket>, ExtensionError> {
        let (operation_guard, supervisor, _lifecycle) = loop {
            let lifecycle_handles =
                self.registry
                    .extensions
                    .read()
                    .await
                    .iter()
                    .find_map(|hosted| {
                        (hosted.manifest.id() == extension_id).then(|| {
                            (
                                Arc::clone(&hosted.operation_gate),
                                hosted.supervisor.control(),
                            )
                        })
                    });
            let operation_guard = match &lifecycle_handles {
                Some((gate, _)) => Some(Arc::clone(gate).lock_owned().await),
                None => None,
            };
            let supervisor = lifecycle_handles
                .as_ref()
                .map(|(_, supervisor)| supervisor.clone());
            if let Some(supervisor) = &supervisor {
                supervisor.begin_draining().await?;
            }
            let lifecycle = self.coordination.registry.lock().await;
            let handles_are_current = self
                .registry
                .extensions
                .read()
                .await
                .iter()
                .find(|hosted| hosted.manifest.id() == extension_id)
                .map(|hosted| {
                    lifecycle_handles.as_ref().is_some_and(|(gate, control)| {
                        Arc::ptr_eq(gate, &hosted.operation_gate)
                            && control.same_generation(&hosted.supervisor.control())
                    })
                })
                .unwrap_or(lifecycle_handles.is_none());
            if handles_are_current {
                break (operation_guard, supervisor, lifecycle);
            }
        };
        let hosted = {
            let mut extensions = self.registry.extensions.write().await;
            let Some(position) = extensions
                .iter()
                .position(|hosted| hosted.manifest.id() == extension_id)
            else {
                return Ok(None);
            };
            let hosted = extensions.remove(position);
            self.rebuild_index(&extensions);
            hosted
        };

        let operation_guard = operation_guard.ok_or_else(|| {
            ExtensionError::Internal(format!(
                "extension {extension_id} lost its lifecycle gate during retirement"
            ))
        })?;
        let supervisor = supervisor.ok_or_else(|| {
            ExtensionError::Internal(format!(
                "extension {extension_id} lost its supervisor during retirement"
            ))
        })?;
        if !supervisor.same_generation(&hosted.supervisor.control()) {
            return Err(ExtensionError::Internal(format!(
                "extension {extension_id} changed generation during retirement"
            )));
        }
        self.diagnostics.write().remove(extension_id);
        let retirement = self.retirements.retire(
            hosted,
            reason,
            self.operation_timeout,
            operation_guard,
            self.host_router(),
        );
        drop(_lifecycle);
        Ok(Some(retirement))
    }

    /// 停止所有已注册扩展。用于宿主进程关闭。
    pub async fn shutdown(&self) -> Vec<String> {
        let _shutdown = self.coordination.shutdown.lock().await;
        self.shutting_down.store(true, Ordering::Release);
        // 等待已进入注册/注销临界区的调用发布完最终 registry 状态。
        {
            let _lifecycle = self.coordination.registry.lock().await;
        }
        let source = self.coordination.source_reconcile.lock().await;
        let ids = {
            let current = self.registry.extensions.read().await;
            let plan = dependency::DependencyPlan::analyze(
                &current
                    .iter()
                    .map(|h| h.manifest.service_declaration())
                    .collect::<Vec<_>>(),
            );
            let mut ids = plan.order.into_iter().rev().collect::<Vec<_>>();
            for hosted in current.iter() {
                if !ids.iter().any(|id| id == hosted.manifest.id()) {
                    ids.push(hosted.manifest.id().to_owned());
                }
            }
            ids
        };
        let mut errors = Vec::new();
        for id in ids {
            match self
                .unregister_with_retirement(&id, StopReason::Shutdown)
                .await
            {
                Ok(Some(ticket)) => {
                    if let Err(error) = ticket.wait().await {
                        errors.push(error.to_string());
                    }
                },
                Ok(None) => {},
                Err(error) => errors.push(format!("failed to stop extension {id}: {error}")),
            }
        }
        drop(source);
        // unregister 在释放 registry 锁前登记 retirement；此屏障保证 drain
        // 之后不会再出现属于本次 shutdown 的退休任务。
        {
            let _lifecycle = self.coordination.registry.lock().await;
        }
        errors.extend(self.retirements.drain().await);
        let mut observers = std::mem::take(&mut *self.failure_observers.lock());
        observers.abort_all();
        while let Some(result) = observers.join_next().await {
            if let Err(error) = result
                && !error.is_cancelled()
            {
                errors.push(error.to_string());
            }
        }
        let session_ops = {
            let mut bindings = self.bindings.write();
            bindings.runtime_change_publisher = None;
            bindings.startup_event_tx = None;
            Arc::clone(&bindings.session_ops)
        };
        *session_ops
            .write()
            .unwrap_or_else(|error| error.into_inner()) = None;
        errors
    }

    /// 返回当前已注册扩展的 id 列表。
    #[cfg(any(test, feature = "testing"))]
    pub async fn registered_extension_ids(&self) -> Vec<String> {
        self.registry
            .extensions
            .read()
            .await
            .iter()
            .map(|hosted| hosted.manifest.id().to_owned())
            .collect()
    }

    // ExtensionOrigin::Direct 仅存在于 test/testing cfg;非 testing 构建中该 None 臂被编译掉,
    // filter_map 看似可退化为 map,但 testing 构建需要它——lint 对跨 cfg 形态属误报。
    #[allow(clippy::unnecessary_filter_map)]
    pub(crate) async fn registered_source_extensions(&self) -> Vec<RegisteredSourceExtension> {
        self.registry
            .extensions
            .read()
            .await
            .iter()
            .filter_map(|hosted| match &hosted.origin {
                #[cfg(any(test, feature = "testing"))]
                ExtensionOrigin::Direct => None,
                ExtensionOrigin::Source { key, fingerprint } => Some(RegisteredSourceExtension {
                    id: hosted.manifest.id().to_owned(),
                    key: key.clone(),
                    fingerprint: fingerprint.clone(),
                }),
            })
            .collect()
    }

    pub(crate) async fn begin_source_transaction(self: &Arc<Self>) -> OwnedMutexGuard<()> {
        Arc::clone(&self.coordination.source_reconcile)
            .lock_owned()
            .await
    }

    pub(crate) async fn affected_service_dependents(
        &self,
        roots: Vec<String>,
    ) -> std::collections::BTreeSet<String> {
        let current = self.registry.extensions.read().await;
        let declarations = current
            .iter()
            .map(|h| h.manifest.service_declaration())
            .collect::<Vec<_>>();
        dependency::DependencyPlan::analyze(&declarations).affected(roots)
    }

    pub(crate) async fn prepare_source_generation(
        self: &Arc<Self>,
        source_transaction: OwnedMutexGuard<()>,
        entries: Vec<SourceGenerationEntry>,
        startup_working_dir: Option<&str>,
    ) -> Result<PreparedExtensionGeneration, ExtensionError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(ExtensionError::Internal(
                "extension runner is shutting down".into(),
            ));
        }

        let current_sources = self.registered_source_extensions().await;
        let desired_sources = entries
            .iter()
            .map(|entry| match entry {
                SourceGenerationEntry::Retain {
                    id,
                    key,
                    fingerprint,
                } => (id.clone(), key.clone(), fingerprint.clone()),
                SourceGenerationEntry::Start {
                    extension,
                    key,
                    fingerprint,
                    ..
                } => (
                    extension.manifest().id().to_owned(),
                    key.clone(),
                    fingerprint.clone(),
                ),
            })
            .collect::<Vec<_>>();
        let current_source_set = current_sources
            .iter()
            .map(|current| {
                (
                    current.id.clone(),
                    current.key.clone(),
                    current.fingerprint.clone(),
                )
            })
            .collect::<std::collections::HashSet<_>>();
        for entry in &entries {
            if let SourceGenerationEntry::Retain {
                id,
                key,
                fingerprint,
            } = entry
                && !current_source_set.contains(&(id.clone(), key.clone(), fingerprint.clone()))
            {
                return Err(ExtensionError::Internal(format!(
                    "retained extension {id} is not part of the active source generation"
                )));
            }
        }
        let desired_source_set = desired_sources
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        let changed = entries
            .iter()
            .any(|entry| matches!(entry, SourceGenerationEntry::Start { .. }))
            || current_source_set != desired_source_set
            // Blocked declarations have no registered source instance to account for their removal.
            || !self.registry.blocked.read().is_empty();

        let mut resolved = Vec::with_capacity(entries.len());
        for entry in entries {
            match entry {
                SourceGenerationEntry::Retain {
                    id,
                    key,
                    fingerprint,
                } => resolved.push(ResolvedSourceEntry::Retain {
                    id,
                    key,
                    fingerprint,
                }),
                SourceGenerationEntry::Start {
                    extension,
                    key,
                    fingerprint,
                    config,
                } => {
                    let manifest = extension.manifest();
                    let extension_id = manifest.id().to_owned();
                    self.record_stage_running(&extension_id, DiagnosticStage::Register);
                    let started = std::time::Instant::now();
                    let mut registrar = Registrar::new();
                    extension.register(&mut registrar);
                    let (manifest, registrations) = match registrar.finish(manifest) {
                        Ok(registration) => registration,
                        Err(error) => {
                            let error = ExtensionError::from(error);
                            self.record_stage_result(
                                &extension_id,
                                DiagnosticStage::Register,
                                Some(started.elapsed()),
                                StageOutcome::Failed(error.to_string()),
                            );
                            return Err(error);
                        },
                    };
                    self.record_stage_result(
                        &extension_id,
                        DiagnosticStage::Register,
                        Some(started.elapsed()),
                        StageOutcome::Succeeded,
                    );
                    resolved.push(ResolvedSourceEntry::Start(Box::new(
                        ResolvedSourceExtension {
                            extension,
                            manifest: ResolvedExtensionManifest {
                                author: manifest,
                                registrations,
                            },
                            key,
                            fingerprint,
                            config,
                        },
                    )));
                },
            }
        }

        {
            let extensions = self.registry.extensions.read().await;
            let mut accepted = extensions
                .iter()
                .filter(|hosted| match &hosted.origin {
                    #[cfg(any(test, feature = "testing"))]
                    ExtensionOrigin::Direct => true,
                    ExtensionOrigin::Source { key, fingerprint } => resolved.iter().any(|entry| {
                        matches!(
                            entry,
                            ResolvedSourceEntry::Retain {
                                id,
                                key: retained_key,
                                fingerprint: retained_fingerprint,
                            } if hosted.manifest.id() == id
                                && key == retained_key
                                && fingerprint == retained_fingerprint
                        )
                    }),
                })
                .map(|hosted| &hosted.manifest)
                .collect::<Vec<_>>();
            for candidate in resolved.iter().filter_map(|entry| match entry {
                ResolvedSourceEntry::Retain { .. } => None,
                ResolvedSourceEntry::Start(candidate) => Some(candidate.as_ref()),
            }) {
                validate_registration_conflicts(
                    candidate.manifest.id(),
                    &candidate.manifest.registrations,
                    &accepted,
                )?;
                accepted.push(&candidate.manifest);
            }
        }

        for candidate in resolved.iter().filter_map(|entry| match entry {
            ResolvedSourceEntry::Retain { .. } => None,
            ResolvedSourceEntry::Start(candidate) => Some(candidate.as_ref()),
        }) {
            let config = extension_config(candidate.manifest.id(), candidate.config.clone());
            candidate.extension.validate_config(&config)?;
        }

        let (plan, blocked) = {
            let current = self.registry.extensions.read().await;
            let manifests = resolved
                .iter()
                .map(|entry| match entry {
                    ResolvedSourceEntry::Start(candidate) => Ok(&candidate.manifest),
                    ResolvedSourceEntry::Retain { id, .. } => current
                        .iter()
                        .find(|hosted| hosted.manifest.id() == id)
                        .map(|hosted| &hosted.manifest)
                        .ok_or_else(|| {
                            ExtensionError::Internal(format!("retained extension {id} disappeared"))
                        }),
                })
                .collect::<Result<Vec<_>, _>>()?;
            let declarations = manifests
                .iter()
                .map(|manifest| manifest.service_declaration())
                .collect::<Vec<_>>();
            let plan = dependency::DependencyPlan::analyze(&declarations);
            let blocked = manifests
                .into_iter()
                .filter_map(|manifest| {
                    let reasons = plan.blocked.get(manifest.id())?;
                    let mut declaration =
                        snapshot::declaration_snapshot(manifest, 0, ExtensionRuntimeState::Stopped);
                    declaration.blocked_reasons = reasons.clone();
                    Some(declaration)
                })
                .collect();
            (plan, blocked)
        };
        resolved.retain(|entry| !plan.blocked.contains_key(entry.id()));
        let activation_order = plan
            .order
            .iter()
            .enumerate()
            .map(|(position, id)| (id.as_str(), position))
            .collect::<std::collections::HashMap<_, _>>();
        resolved.sort_by_key(|entry| activation_order.get(entry.id()).copied());

        let retained = resolved
            .iter()
            .filter_map(|entry| match entry {
                ResolvedSourceEntry::Retain {
                    id,
                    key,
                    fingerprint,
                } => Some((id.clone(), key.clone(), fingerprint.clone())),
                ResolvedSourceEntry::Start(_) => None,
            })
            .collect::<std::collections::HashSet<_>>();
        let retiring_gates = self
            .registry
            .extensions
            .read()
            .await
            .iter()
            .filter_map(|hosted| match &hosted.origin {
                #[cfg(any(test, feature = "testing"))]
                ExtensionOrigin::Direct => None,
                ExtensionOrigin::Source { key, fingerprint }
                    if retained.contains(&(
                        hosted.manifest.id().to_owned(),
                        key.clone(),
                        fingerprint.clone(),
                    )) =>
                {
                    None
                },
                ExtensionOrigin::Source { .. } => Some(Arc::clone(&hosted.operation_gate)),
            })
            .collect::<Vec<_>>();
        let mut prepared_generation = PreparedExtensionGeneration {
            index: self.registry.index.load_full(),
            blocked,
            runner: Arc::clone(self),
            _source_transaction: Some(source_transaction),
            entries: Vec::with_capacity(resolved.len()),
            retiring_gates,
            changed,
        };
        for entry in resolved {
            let prepared = match entry {
                ResolvedSourceEntry::Retain {
                    id,
                    key,
                    fingerprint,
                } => PreparedSourceEntry::Retain {
                    id,
                    key,
                    fingerprint,
                },
                ResolvedSourceEntry::Start(candidate) => match self
                    .start_source_candidate(*candidate, startup_working_dir)
                    .await
                {
                    Ok(candidate) => PreparedSourceEntry::Start(Box::new(candidate)),
                    Err(error) => {
                        prepared_generation.abort().await;
                        return Err(error);
                    },
                },
            };
            prepared_generation.entries.push(prepared);
        }

        if changed {
            let current = self.registry.extensions.read().await;
            let kept = current.iter().filter(|hosted| match &hosted.origin {
                #[cfg(any(test, feature = "testing"))]
                ExtensionOrigin::Direct => true,
                ExtensionOrigin::Source { key, fingerprint } => retained.contains(&(
                    hosted.manifest.id().to_owned(),
                    key.clone(),
                    fingerprint.clone(),
                )),
            });
            let fresh = prepared_generation
                .entries
                .iter()
                .filter_map(|entry| match entry {
                    PreparedSourceEntry::Start(prepared) => Some(&prepared.hosted),
                    PreparedSourceEntry::Retain { .. } => None,
                });
            let generation = self.registry.publication.lock().generation.wrapping_add(1);
            prepared_generation.index =
                Arc::new(build_handler_index(kept.chain(fresh), generation));
        }

        Ok(prepared_generation)
    }

    async fn start_source_candidate(
        self: &Arc<Self>,
        candidate: ResolvedSourceExtension,
        startup_working_dir: Option<&str>,
    ) -> Result<PreparedSourceExtension, ExtensionError> {
        let ResolvedSourceExtension {
            extension,
            manifest,
            key,
            fingerprint,
            config,
        } = candidate;
        let extension_id = manifest.id().to_owned();
        let capabilities = manifest.capabilities().to_vec();
        let tasks = suspended_extension_tasks(extension_id.clone());
        let generation_gate = ExtensionGenerationGate::candidate();
        let public_http_dispatcher = GenerationPublicHttpDispatcher::for_candidate(self);
        let service_dispatcher = service::ServiceDispatcher::candidate(
            self.extension_call_context_factory(),
            self.operation_timeout,
        );
        let instance_id = ExtensionInstanceId::new();
        let operation_gate = Arc::new(AsyncMutex::new(()));
        let operation_guard = Arc::clone(&operation_gate).lock_owned().await;
        let runtime_config = extension_config(&extension_id, config);
        let startup_event_tx = self.bindings.read().startup_event_tx.clone();
        let call = retain_call_cancellation(
            self.extension_call_context_factory()
                .make_extension_call_context(
                    &extension_id,
                    instance_id,
                    &capabilities,
                    manifest.registrations.custom_event_declarations(),
                    tasks.clone(),
                    ExtensionCallContextInput {
                        working_dir: startup_working_dir.map(std::path::PathBuf::from),
                        event_tx: startup_event_tx,
                        generation_gate: generation_gate.clone(),
                        public_http_dispatcher: Some(public_http_dispatcher.clone()),
                        service_dispatcher: Some(service_dispatcher.clone()),
                        external_transport: extension.uses_external_transport(),
                        ..ExtensionCallContextInput::unscoped(tasks.cancellation())
                    },
                ),
        );
        let context = extension_start_context(
            call,
            tasks.clone(),
            runtime_config,
            startup_working_dir.map(std::path::PathBuf::from),
        );
        let pending = self.retirements.pending_registration(
            PendingRegistrationResources {
                extension_id: extension_id.clone(),
                instance_id,
                extension: Arc::clone(&extension),
                tasks: tasks.clone(),
                generation_gate: generation_gate.clone(),
                host_router: self.host_router(),
            },
            operation_guard,
            self.operation_timeout,
        );

        self.record_stage_running(&extension_id, DiagnosticStage::Start);
        let started = std::time::Instant::now();
        let start_result = AssertUnwindSafe(self.run_with_timeout(extension.start(context)))
            .catch_unwind()
            .await;
        let start_error = match start_result {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(_) => Some(ExtensionError::Internal(format!(
                "extension {extension_id} start panicked"
            ))),
        };
        if let Some(error) = start_error {
            self.record_stage_result(
                &extension_id,
                DiagnosticStage::Start,
                Some(started.elapsed()),
                StageOutcome::Failed(error.to_string()),
            );
            match pending.retire() {
                Ok(retirement) => {
                    if let Err(rollback) = retirement.wait().await {
                        tracing::warn!(extension_id, error = %rollback, "candidate startup rollback failed");
                    }
                },
                Err(rollback) => {
                    tracing::warn!(extension_id, error = %rollback, "candidate startup rollback handoff failed");
                },
            }
            return Err(error);
        }
        self.record_stage_result(
            &extension_id,
            DiagnosticStage::Start,
            Some(started.elapsed()),
            StageOutcome::Succeeded,
        );
        let operation_guard = pending
            .disarm()
            .map_err(|error| ExtensionError::Internal(error.to_string()))?;
        if let Some(failure) = extension.runtime_failure() {
            self.observe_failure(
                extension_id.clone(),
                instance_id,
                failure,
                tasks.cancellation(),
            );
        }
        Ok(PreparedSourceExtension {
            hosted: HostedExtension {
                extension,
                manifest,
                origin: ExtensionOrigin::Source { key, fingerprint },
                instance_id,
                tasks,
                operation_gate,
                supervisor: ExtensionSupervisor::spawn(extension_id),
                publication_lease: ExtensionPublicationLease::new(),
                generation_gate,
                public_http_dispatcher,
                service_dispatcher,
            },
            operation_guard,
        })
    }

    async fn abort_prepared_source_extensions(&self, prepared: Vec<PreparedSourceExtension>) {
        let retirements = prepared
            .into_iter()
            .map(|prepared| {
                self.retirements.retire(
                    prepared.hosted,
                    StopReason::StartupFailed,
                    self.operation_timeout,
                    prepared.operation_guard,
                    self.host_router(),
                )
            })
            .collect::<Vec<_>>();
        for retirement in retirements {
            if let Err(error) = retirement.wait().await {
                tracing::warn!(%error, "candidate extension rollback failed");
            }
        }
    }

    fn rebuild_index(&self, extensions: &[HostedExtension]) {
        self.rebuild_index_before_stable(extensions, |_| {});
    }

    fn rebuild_index_before_stable(
        &self,
        extensions: &[HostedExtension],
        before_stable: impl FnOnce(u64),
    ) {
        let _publication = RuntimePublicationGuard::begin(
            &self.registry.publication,
            &self.registry.publication_stable,
        );
        let generation = {
            let mut publication = self.registry.publication.lock();
            let generation = publication.generation.wrapping_add(1);
            publication.pending_generation = Some(generation);
            generation
        };
        let index = Arc::new(build_handler_index(extensions, generation));
        log_handler_dispatch_order(&index);
        for hosted in extensions {
            hosted.public_http_dispatcher.bind(&index);
            hosted.supervisor.mark_ready(generation);
        }
        before_stable(generation);
        let previous_index = self.registry.index.swap(Arc::clone(&index));
        for hosted in extensions {
            hosted.service_dispatcher.bind(&index);
        }
        drop(previous_index);
    }

    /// Composition-root callback for runtime changes outside a configuration transaction.
    /// Called inside the publication barrier; must not call back into the runner.
    pub fn bind_runtime_change_publisher(&self, publish: impl Fn(u64) + Send + Sync + 'static) {
        self.bindings.write().runtime_change_publisher = Some(Arc::new(publish));
    }

    /// 绑定会话原子操作能力。
    pub fn bind_session_ops(&self, ops: Arc<dyn SessionOperations>) {
        let session_ops = self.session_ops_ref();
        *session_ops
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(ops);
    }

    /// 获取共享的 session_ops 引用。
    fn session_ops_ref(&self) -> Arc<StdRwLock<Option<Arc<dyn SessionOperations>>>> {
        Arc::clone(&self.bindings.read().session_ops)
    }

    #[cfg(any(test, feature = "testing"))]
    pub async fn count(&self) -> usize {
        self.registry.extensions.read().await.len()
    }

    /// 为后续启动的扩展绑定启动阶段自定义事件通道。
    ///
    /// 该通道不属于某个 session；宿主负责决定如何消费这些进程级事件。
    pub fn bind_startup_event_channel(&self, event_tx: mpsc::UnboundedSender<EventPayload>) {
        self.bindings.write().startup_event_tx = Some(event_tx.into());
    }
}

impl ExtensionView {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    fn spawn_extension_task<F>(&self, extension_id: &str, task_name: &'static str, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let generation = self.index.extensions.get(extension_id);
        if let Some(generation) = generation {
            generation.tasks.spawn(task_name, fut);
        } else {
            tracing::debug!(
                extension_id,
                task = task_name,
                "skip spawning task for stopped extension"
            );
        }
    }

    #[tracing::instrument(
        name = "extension.invoke",
        skip(self, cancellation, future),
        fields(extension_id, operation = hook_name, generation = self.generation)
    )]
    async fn run_recorded_hook<T>(
        &self,
        extension_id: &str,
        hook_name: &'static str,
        cancellation: tokio_util::sync::CancellationToken,
        future: impl std::future::Future<Output = Result<T, ExtensionError>>,
    ) -> Result<T, ExtensionError> {
        let _call_lifetime = cancellation.clone().drop_guard();
        let admission = self.index.extensions.get(extension_id).ok_or_else(|| {
            ExtensionError::NotFound(format!(
                "extension {extension_id} generation is no longer available"
            ))
        })?;
        let draining = admission.admission.draining_token();
        let _admission = admission.admission.acquire().await?;
        let started = std::time::Instant::now();
        let future = tokio::time::timeout(self.operation_timeout, future);
        tokio::pin!(future);
        let outcome = tokio::select! {
            biased;
            outcome = &mut future => outcome,
            () = draining.cancelled() => {
                cancellation.cancel();
                future.await
            },
        };
        match outcome {
            Ok(result) => {
                self.record_hook_result(
                    extension_id,
                    hook_name,
                    started.elapsed(),
                    result.as_ref().err().map(ToString::to_string),
                    false,
                );
                result
            },
            Err(_) => {
                cancellation.cancel();
                let error = ExtensionError::Timeout(self.operation_timeout.as_millis() as u64);
                self.record_hook_result(
                    extension_id,
                    hook_name,
                    started.elapsed(),
                    Some(error.to_string()),
                    true,
                );
                Err(error)
            },
        }
    }

    /// 按 [`HookMode`] 分发单个 handler 调用。
    ///
    /// Blocking 记录诊断并返回 `Ok(Some(result))`;Advisory 记录诊断但仅告警吞错;
    /// NonBlocking 派生扩展任务即发即弃。后两者返回 `Ok(None)`。
    /// `names` 是 `(诊断记录的 hook 名, 派生任务与告警文案的 task 名)`——provider
    /// 钩子两者不同(诊断按事件区分,任务沿用 "provider")。
    async fn dispatch_hook_by_mode<H, F, Fut, R>(
        &self,
        extension_id: &str,
        names: (&'static str, &'static str),
        mode: HookMode,
        handler: &Arc<H>,
        invoke: F,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> Result<Option<R>, ExtensionError>
    where
        H: ?Sized + Send + Sync + 'static,
        F: FnOnce(Arc<H>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<R, ExtensionError>> + Send + 'static,
        R: Send + 'static,
    {
        let (hook_name, task_name) = names;
        match mode {
            HookMode::Blocking => self
                .run_recorded_hook(
                    extension_id,
                    hook_name,
                    cancellation,
                    invoke(Arc::clone(handler)),
                )
                .await
                .map(Some),
            HookMode::Advisory => {
                if let Err(e) = self
                    .run_recorded_hook(
                        extension_id,
                        hook_name,
                        cancellation,
                        invoke(Arc::clone(handler)),
                    )
                    .await
                {
                    tracing::warn!(error = %e, "advisory {} handler failed", task_name);
                }
                Ok(None)
            },
            HookMode::NonBlocking => {
                let view = self.clone();
                let extension_id_owned = extension_id.to_owned();
                let future = invoke(Arc::clone(handler));
                self.spawn_extension_task(extension_id, task_name, async move {
                    if let Err(e) = view
                        .run_recorded_hook(&extension_id_owned, hook_name, cancellation, future)
                        .await
                    {
                        tracing::warn!(error = %e, "non-blocking {} handler failed", task_name);
                    }
                });
                Ok(None)
            },
        }
    }

    fn make_hook_call_context(
        &self,
        extension_id: &str,
        runtime: &RuntimeHookCallContext,
    ) -> Result<(ExtensionCallContext, tokio_util::sync::CancellationToken), ExtensionError> {
        let caller_cancellation = runtime.cancellation().child_token();
        let call = self.make_registered_extension_call_context(
            extension_id,
            ExtensionCallContextInput::from_hook(runtime, caller_cancellation),
        )?;
        let cancellation = call.cancellation().clone();
        Ok((call, cancellation))
    }

    fn record_hook_result(
        &self,
        extension_id: &str,
        hook: &'static str,
        elapsed: Duration,
        error: Option<String>,
        timed_out: bool,
    ) {
        let mut diagnostics = self.diagnostics.write();
        let entry = diagnostics.entry(extension_id.to_string()).or_default();
        entry.hook_calls = entry.hook_calls.saturating_add(1);
        if timed_out {
            entry.hook_timeouts = entry.hook_timeouts.saturating_add(1);
        }
        entry.last_hook = Some(hook.to_string());
        entry.last_duration_ms = Some(elapsed.as_millis() as u64);
        entry.last_error = error;
    }

    // ─── 类型化分发方法 ──────────────────────────────────────────────

    /// 按确定顺序折叠所有工具参数变换。
    pub(crate) async fn transform_tool_input(
        &self,
        mut ctx: RuntimePreToolUseContext,
    ) -> Result<serde_json::Value, ExtensionError> {
        for (extension_id, target, handler) in &self.index.tool_input_transform {
            if !target.matches(ctx.tool_name()) {
                continue;
            }
            let (call, cancellation) = self.make_hook_call_context(extension_id, ctx.call())?;
            let handler_ctx = author_hook_context(call, &ctx);
            let handler = Arc::clone(handler);
            match self
                .run_recorded_hook(
                    extension_id,
                    "tool_input_transform",
                    cancellation,
                    handler.transform(handler_ctx),
                )
                .await?
            {
                ToolInputTransformResult::Unchanged => {},
                ToolInputTransformResult::Replace { tool_input } => {
                    replace_pre_tool_input(&mut ctx, tool_input);
                },
            }
        }
        Ok(ctx.tool_input().clone())
    }

    /// 在同一份最终参数上组合所有 PreToolUse 准入决策。
    pub(crate) async fn emit_pre_tool_use(
        &self,
        ctx: RuntimePreToolUseContext,
    ) -> Result<PreToolUseAdmission, ExtensionError> {
        let mut requirements = Vec::new();
        for (extension_id, target, handler) in &self.index.pre_tool_use {
            if !target.matches(ctx.tool_name()) {
                continue;
            }
            let (call, cancellation) = self.make_hook_call_context(extension_id, ctx.call())?;
            let handler_ctx = author_hook_context(call, &ctx);
            let handler = Arc::clone(handler);
            let result = self
                .run_recorded_hook(
                    extension_id,
                    "pre_tool_use",
                    cancellation,
                    handler.handle(handler_ctx),
                )
                .await?;
            match result {
                PreToolUseResult::Block { reason } => {
                    return Ok(PreToolUseAdmission::Block { reason });
                },
                PreToolUseResult::Ask { prompt, rule_key } => {
                    requirements.push(PreToolUseRequirement {
                        prompt,
                        rule_key: rule_key
                            .map(|rule_key| format!("extension:{extension_id}:{rule_key}")),
                    });
                },
                PreToolUseResult::Allow => {},
            }
        }
        if requirements.is_empty() {
            Ok(PreToolUseAdmission::Allow)
        } else {
            Ok(PreToolUseAdmission::Ask { requirements })
        }
    }

    /// PostToolUse 钩子分发。
    pub(crate) async fn emit_post_tool_use(
        &self,
        ctx: RuntimePostToolUseContext,
    ) -> Result<PostToolUseResult, ExtensionError> {
        let index = &self.index;
        let mut ctx = ctx;
        let mut modified = false;

        for (extension_id, mode, target, handler) in &index.post_tool_use {
            if !target.matches(ctx.tool_name()) {
                continue;
            }
            let (call, cancellation) = self.make_hook_call_context(extension_id, ctx.call())?;
            let handler_ctx = author_hook_context(call, &ctx);
            let Some(result) = self
                .dispatch_hook_by_mode(
                    extension_id,
                    ("post_tool_use", "post_tool_use"),
                    *mode,
                    handler,
                    move |handler: Arc<dyn PostToolUseHandler>| async move {
                        handler.handle(handler_ctx).await
                    },
                    cancellation,
                )
                .await?
            else {
                continue;
            };
            match result {
                PostToolUseResult::Block { reason } => {
                    return Ok(PostToolUseResult::Block { reason });
                },
                PostToolUseResult::ModifyResult { content } => {
                    replace_post_tool_result(&mut ctx, content);
                    modified = true;
                },
                PostToolUseResult::Allow => {},
            }
        }
        if modified {
            Ok(PostToolUseResult::ModifyResult {
                content: ctx.tool_result().content.clone(),
            })
        } else {
            Ok(PostToolUseResult::Allow)
        }
    }

    async fn run_before_provider_request_chain(
        &self,
        ctx: &mut RuntimeProviderContext,
        chain: &mut ProviderRequestChain,
    ) -> Result<(), ExtensionError> {
        for (extension_id, mode, handler) in &self.index.before_provider_request {
            let (call, cancellation) = self.make_hook_call_context(extension_id, ctx.call())?;
            let handler_ctx = author_hook_context(call, ctx);
            let Some(effect) = self
                .dispatch_hook_by_mode(
                    extension_id,
                    ("before_provider_request", "provider"),
                    *mode,
                    handler,
                    move |handler: Arc<dyn BeforeProviderRequestHandler>| async move {
                        handler.handle(handler_ctx).await
                    },
                    cancellation,
                )
                .await?
            else {
                continue;
            };
            apply_provider_effect_to_ctx_and_chain(chain, ctx, effect);
            if chain.block_reason.is_some() {
                break;
            }
        }
        Ok(())
    }

    /// Provider 钩子分发。
    pub(crate) async fn emit_provider(
        &self,
        event: ProviderEvent,
        ctx: RuntimeProviderContext,
    ) -> Result<ProviderResult, ExtensionError> {
        match event {
            ProviderEvent::BeforeRequest => {
                let mut ctx = ctx;
                let mut chain = ProviderRequestChain::default();
                self.run_before_provider_request_chain(&mut ctx, &mut chain)
                    .await?;
                Ok(chain_into_provider_result(chain))
            },
            ProviderEvent::AfterResponse => {
                // AfterResponse 固定为 HookMode::Advisory，仅观测并丢弃返回值。
                for (extension_id, handler) in &self.index.after_provider_response {
                    let (call, cancellation) =
                        self.make_hook_call_context(extension_id, ctx.call())?;
                    let handler_ctx = author_hook_context(call, &ctx);
                    let _ = self
                        .dispatch_hook_by_mode(
                            extension_id,
                            ("after_provider_response", "provider"),
                            HookMode::Advisory,
                            handler,
                            move |handler: Arc<dyn ProviderHandler>| async move {
                                handler.handle(handler_ctx).await
                            },
                            cancellation,
                        )
                        .await?;
                }
                Ok(ProviderResult::Allow)
            },
        }
    }

    /// Prepare request-local provider rewrites and contributions without consuming backing state.
    pub(crate) async fn prepare_provider_request(
        &self,
        ctx: RuntimeProviderContext,
    ) -> Result<ProviderRequestPreparation, ExtensionError> {
        let mut ctx = ctx;
        let mut chain = ProviderRequestChain::default();
        self.run_before_provider_request_chain(&mut ctx, &mut chain)
            .await?;
        if chain.block_reason.is_some() {
            return Ok(ProviderRequestPreparation::from_chain(
                chain,
                ProviderRequestAcknowledgements::default(),
            ));
        }

        let mut acknowledgements = ProviderRequestAcknowledgements::default();
        for (extension_id, handler) in &self.index.provider_contributions {
            let (call, cancellation) = self.make_hook_call_context(extension_id, ctx.call())?;
            let handler_ctx = author_hook_context(call, &ctx);
            let Some(contribution) = self
                .run_recorded_hook(
                    extension_id,
                    "provider_contribution_prepare",
                    cancellation,
                    handler.prepare(handler_ctx),
                )
                .await?
            else {
                continue;
            };
            let (contribution_id, effect) = contribution.into_parts();
            let handler: Arc<dyn ProviderContributionHandler> = Arc::clone(handler);
            acknowledgements.push_runtime(
                extension_id.clone(),
                Arc::new(handler) as Arc<dyn std::any::Any + Send + Sync>,
                contribution_id,
            );
            let effect = match effect {
                PreparedProviderEffect::Unchanged => continue,
                PreparedProviderEffect::ReplaceMessages(messages) => {
                    ProviderRequestEffect::ReplaceMessages { messages }
                },
                PreparedProviderEffect::AppendMessages(messages) => {
                    ProviderRequestEffect::AppendMessages { messages }
                },
            };
            apply_provider_effect_to_ctx_and_chain(&mut chain, &mut ctx, effect);
        }
        Ok(ProviderRequestPreparation::from_chain(
            chain,
            acknowledgements,
        ))
    }

    pub(crate) async fn emit_provider_request_error(
        &self,
        ctx: RuntimeProviderRequestErrorContext,
    ) -> Result<ProviderRequestErrorEffect, ExtensionError> {
        for (extension_id, options, handler) in &self.index.provider_request_error {
            let used = ctx.retries_for_hook(extension_id);
            if used >= options.max_retries {
                tracing::debug!(
                    extension_id = %extension_id,
                    attempt = ctx.attempt(),
                    retries_for_hook = used,
                    max_retries = options.max_retries,
                    "ProviderRequestError: extension retry budget exhausted"
                );
                continue;
            }
            let (call, cancellation) = self.make_hook_call_context(extension_id, ctx.call())?;
            let handler_ctx = author_hook_context(call, &ctx);
            let effect = self
                .run_recorded_hook(
                    extension_id,
                    "provider_request_error",
                    cancellation,
                    handler.handle(handler_ctx),
                )
                .await?;
            if !matches!(effect, ProviderRequestErrorEffect::Fail) {
                ctx.record_hook_retry(extension_id);
                return Ok(effect);
            }
        }
        Ok(ProviderRequestErrorEffect::Fail)
    }
}

fn apply_provider_effect_to_ctx_and_chain(
    chain: &mut ProviderRequestChain,
    ctx: &mut RuntimeProviderContext,
    effect: ProviderRequestEffect,
) {
    if chain.block_reason.is_some() {
        return;
    }
    match effect {
        ProviderRequestEffect::Allow => {},
        ProviderRequestEffect::Block { reason } => {
            chain.fold_effect(ProviderRequestEffect::Block { reason });
        },
        ProviderRequestEffect::ReplaceMessages { messages } => {
            replace_provider_messages(ctx, messages.clone());
            chain.fold_effect(ProviderRequestEffect::ReplaceMessages { messages });
        },
        ProviderRequestEffect::AppendMessages { messages } => {
            append_provider_messages(ctx, messages.clone());
            chain.fold_effect(ProviderRequestEffect::AppendMessages { messages });
        },
        ProviderRequestEffect::OverrideModel {
            profile_name,
            model_id,
        } => {
            if let Some(candidate) = ctx.candidate_models().iter().find(|candidate| {
                candidate.model_id == model_id
                    && (profile_name.is_empty() || candidate.profile_name == profile_name)
            }) {
                ctx.replace_model(astrcode_extension_sdk::config::ModelSelection {
                    profile_name: candidate.profile_name.clone(),
                    model: candidate.model_id.clone(),
                    provider_kind: candidate.provider_kind.clone(),
                });
            } else if ctx.candidate_models().is_empty() {
                ctx.replace_model(astrcode_extension_sdk::config::ModelSelection {
                    profile_name: profile_name.clone(),
                    model: model_id.clone(),
                    provider_kind: ctx.call().model().provider_kind.clone(),
                });
            }
            chain.fold_effect(ProviderRequestEffect::OverrideModel {
                profile_name,
                model_id,
            });
        },
        ProviderRequestEffect::ReplaceTools { tools } => {
            let (narrowed, rejected) = narrow_provider_tools(ctx.tools(), &tools);
            for tool_name in rejected {
                tracing::warn!(
                    tool_name = %tool_name,
                    "BeforeProviderRequest ReplaceTools attempted to include a tool outside \
                     current visible_tools; ignoring"
                );
            }
            replace_provider_tools(ctx, narrowed.clone());
            chain.fold_effect(ProviderRequestEffect::ReplaceTools { tools: narrowed });
        },
        ProviderRequestEffect::OverrideMaxOutputTokens { max_output_tokens } => {
            set_provider_max_output_tokens(ctx, max_output_tokens);
            chain.fold_effect(ProviderRequestEffect::OverrideMaxOutputTokens { max_output_tokens });
        },
        ProviderRequestEffect::Composite(effects) => {
            for child in effects {
                if chain.block_reason.is_some() {
                    break;
                }
                apply_provider_effect_to_ctx_and_chain(chain, ctx, child);
            }
        },
    }
}

fn chain_into_provider_result(chain: ProviderRequestChain) -> ProviderResult {
    if let Some(reason) = chain.block_reason {
        return ProviderResult::Block { reason };
    }
    match chain.messages_rewrite {
        Some(MessagesRewrite::Replace(messages)) => ProviderResult::ReplaceMessages { messages },
        Some(MessagesRewrite::Append(messages)) => ProviderResult::AppendMessages { messages },
        None => ProviderResult::Allow,
    }
}

impl ExtensionView {
    /// Acknowledge every contribution prepared by this exact extension view.
    pub(crate) async fn acknowledge_provider_request(
        &self,
        ctx: RuntimeProviderSettlementContext,
        acknowledgements: ProviderRequestAcknowledgements,
    ) -> Result<(), RuntimePortError> {
        let mut first_error = None;
        for (extension_id, handler, contribution_id) in acknowledgements.into_runtime_entries() {
            let handler = handler
                .downcast::<Arc<dyn ProviderContributionHandler>>()
                .map_err(|_| {
                    RuntimePortError::internal("invalid provider acknowledgement handler type")
                })?;
            let result = match self.make_hook_call_context(&extension_id, ctx.call()) {
                Ok((call, cancellation)) => {
                    let handler_ctx =
                        author_provider_settlement_context(call, &ctx, contribution_id);
                    self.run_recorded_hook(
                        &extension_id,
                        "provider_contribution_acknowledge",
                        cancellation,
                        handler.acknowledge(handler_ctx),
                    )
                    .await
                },
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                tracing::warn!(
                    extension_id,
                    error = %error,
                    "provider contribution acknowledgement failed"
                );
                if first_error.is_none() {
                    first_error = Some(RuntimePortError::from(error));
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// PromptBuild 贡献收集。
    pub(crate) async fn collect_prompt_contributions_typed(
        &self,
        ctx: RuntimePromptBuildContext,
    ) -> Result<PromptContributions, ExtensionError> {
        let index = &self.index;

        let mut collected = PromptContributions::default();
        for (extension_id, handler) in &index.prompt_build {
            let (call, cancellation) = self.make_hook_call_context(extension_id, ctx.call())?;
            let handler_ctx = author_hook_context(call, &ctx);
            let contributions = self
                .run_recorded_hook(
                    extension_id,
                    "prompt_build",
                    cancellation,
                    handler.handle(handler_ctx),
                )
                .await?;
            collected.merge(contributions);
        }
        Ok(collected)
    }

    /// Collect ordered contributions before compacting.
    pub(crate) async fn collect_pre_compact(
        &self,
        ctx: RuntimePreCompactContext,
    ) -> Result<PreCompactResult, ExtensionError> {
        let index = &self.index;
        let mut collected = CompactContributions::default();
        for (extension_id, handler) in &index.pre_compact {
            let (call, cancellation) = self.make_hook_call_context(extension_id, ctx.call())?;
            let handler_ctx = author_hook_context(call, &ctx);
            let result = self
                .run_recorded_hook(
                    extension_id,
                    "pre_compact",
                    cancellation,
                    handler.handle(handler_ctx),
                )
                .await?;
            match result {
                PreCompactResult::Block { reason } => {
                    return Ok(PreCompactResult::Block { reason });
                },
                PreCompactResult::Contributions(c) => {
                    collected.merge(c);
                },
                PreCompactResult::Allow => {},
            }
        }
        if collected.instructions.is_empty() && collected.retained_context.is_empty() {
            Ok(PreCompactResult::Allow)
        } else {
            Ok(PreCompactResult::Contributions(collected))
        }
    }

    /// Notify extensions only after the compact rewrite is durable.
    pub(crate) async fn notify_post_compact(
        &self,
        ctx: RuntimePostCompactContext,
    ) -> Result<(), ExtensionError> {
        let index = &self.index;
        let mut first_error = None;
        for (extension_id, handler) in &index.post_compact {
            let result = match self.make_hook_call_context(extension_id, ctx.call()) {
                Ok((call, cancellation)) => {
                    let handler_ctx = author_hook_context(call, &ctx);
                    self.run_recorded_hook(
                        extension_id,
                        "post_compact",
                        cancellation,
                        handler.handle(handler_ctx),
                    )
                    .await
                },
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                tracing::warn!(
                    extension_id,
                    error = %error,
                    "post_compact handler failed; continuing remaining handlers"
                );
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// LLM 自然结束（无 tool call）后询问扩展是否再跑一个 step。
    ///
    /// 按优先级降序；首个返回 [`ContinueAfterStopResult::ContinueOneStep`] 的 blocking
    /// handler 生效。每个 handler 的每轮预算独立计数，避免无限制扩展耗尽受限扩展的配额。
    pub(crate) async fn emit_continue_after_stop(
        &self,
        ctx: RuntimeContinueAfterStopContext,
    ) -> Result<ContinueAfterStopResult, ExtensionError> {
        let index = &self.index;
        for (extension_id, options, handler) in &index.continue_after_stop {
            let used = ctx.continuations_for_hook(extension_id);
            if !options.allows(used) {
                tracing::debug!(
                    extension_id = %extension_id,
                    continuations_for_hook = used,
                    "ContinueAfterStop: extension continuation limit exhausted"
                );
                continue;
            }
            let (call, cancellation) = self.make_hook_call_context(extension_id, ctx.call())?;
            let handler_ctx = author_hook_context(call, &ctx);
            let result = self
                .run_recorded_hook(
                    extension_id,
                    "continue_after_stop",
                    cancellation,
                    handler.handle(handler_ctx),
                )
                .await?;
            if result == ContinueAfterStopResult::ContinueOneStep {
                ctx.record_hook_continuation(extension_id);
                tracing::debug!(
                    extension_id = %extension_id,
                    "ContinueAfterStop: extension requested one more step"
                );
                return Ok(ContinueAfterStopResult::ContinueOneStep);
            }
        }
        Ok(ContinueAfterStopResult::EndTurn)
    }

    /// 用户消息写入 durable transcript 前的 envelope 变换。
    pub(crate) async fn emit_user_message_envelope(
        &self,
        ctx: RuntimeUserMessageEnvelopeContext,
    ) -> Result<UserMessageEnvelopeResult, ExtensionError> {
        let index = &self.index;
        let mut ctx = ctx;
        let mut modified = false;
        for (extension_id, handler) in &index.user_message_envelope {
            let (call, cancellation) = self.make_hook_call_context(extension_id, ctx.call())?;
            let handler_ctx = author_hook_context(call, &ctx);
            let result = self
                .run_recorded_hook(
                    extension_id,
                    "user_message_envelope",
                    cancellation,
                    handler.handle(handler_ctx),
                )
                .await?;

            match result {
                UserMessageEnvelopeResult::Allow => {},
                UserMessageEnvelopeResult::ReplaceText { text } => {
                    replace_user_message_text(&mut ctx, text);
                    modified = true;
                },
                UserMessageEnvelopeResult::AppendText { text } => {
                    append_user_message_text(&mut ctx, &text);
                    modified = true;
                },
                UserMessageEnvelopeResult::Block { reason } => {
                    return Ok(UserMessageEnvelopeResult::Block { reason });
                },
            }
        }

        if modified {
            Ok(UserMessageEnvelopeResult::ReplaceText {
                text: ctx.text().to_owned(),
            })
        } else {
            Ok(UserMessageEnvelopeResult::Allow)
        }
    }

    /// 通用生命周期事件分发。
    ///
    /// `HookResult::Block` 转换成 `Err(ExtensionError::Blocked)` 返回，让调用方
    /// 的 `?` 正常传播——历史上 callers 拿到 `Ok(Block)` 后没人 match，导致 Block
    /// 形同虚设。这条转换让 lifecycle 的 Block 与 `PreToolUse::Block` 语义对齐：
    /// 都是「显式拦截」，调用方拿到 ExtensionError 后决定中止/降级。
    pub(crate) async fn emit_lifecycle(
        &self,
        event: LifecycleEvent,
        ctx: RuntimeLifecycleContext,
    ) -> Result<(), ExtensionError> {
        let index = &self.index;
        let Some(handlers) = index.lifecycle.get(&event) else {
            return Ok(());
        };

        for (extension_id, mode, handler) in handlers {
            let (call, cancellation) = self.make_hook_call_context(extension_id, ctx.call())?;
            let handler_ctx = author_hook_context(call, &ctx);
            let Some(result) = self
                .dispatch_hook_by_mode(
                    extension_id,
                    (event.as_str(), event.as_str()),
                    *mode,
                    handler,
                    move |handler: Arc<dyn LifecycleHandler>| async move {
                        handler.handle(handler_ctx).await
                    },
                    cancellation,
                )
                .await?
            else {
                continue;
            };
            if let HookResult::Block { reason } = result {
                return Err(ExtensionError::Blocked { reason });
            }
        }
        Ok(())
    }
}

impl ExtensionRunner {
    /// Captures one stable handler index, waiting for an in-progress publication batch.
    pub(crate) async fn extension_view(&self) -> Arc<ExtensionView> {
        loop {
            let publication_stable = self.registry.publication_stable.notified();
            tokio::pin!(publication_stable);
            publication_stable.as_mut().enable();
            let stable_index = {
                let publication = self.registry.publication.lock();
                let index = self.load_index();
                publication
                    .is_stable_generation(index.generation)
                    .then_some(index)
            };
            if let Some(index) = stable_index {
                return self.extension_view_for_index(index);
            }
            publication_stable.await;
        }
    }

    fn turn_extension_view(&self) -> Arc<ExtensionView> {
        self.extension_view_for_index(self.load_index())
    }

    fn extension_view_for_index(&self, index: Arc<HandlerIndex>) -> Arc<ExtensionView> {
        Arc::new(ExtensionView {
            generation: index.generation,
            index,
            diagnostics: Arc::clone(&self.diagnostics),
            operation_timeout: self.operation_timeout,
            call_context_factory: self.extension_call_context_factory(),
        })
    }

    async fn run_with_timeout<T>(
        &self,
        future: impl std::future::Future<Output = Result<T, ExtensionError>>,
    ) -> Result<T, ExtensionError> {
        tokio::time::timeout(self.operation_timeout, future)
            .await
            .map_err(|_| ExtensionError::Timeout(self.operation_timeout.as_millis() as u64))?
    }

    #[cfg(test)]
    async fn transform_tool_input(
        &self,
        ctx: RuntimePreToolUseContext,
    ) -> Result<serde_json::Value, ExtensionError> {
        self.extension_view().await.transform_tool_input(ctx).await
    }

    #[cfg(any(test, feature = "testing"))]
    pub async fn emit_pre_tool_use(
        &self,
        ctx: RuntimePreToolUseContext,
    ) -> Result<PreToolUseAdmission, ExtensionError> {
        self.extension_view().await.emit_pre_tool_use(ctx).await
    }

    #[cfg(test)]
    async fn emit_provider(
        &self,
        event: ProviderEvent,
        ctx: RuntimeProviderContext,
    ) -> Result<ProviderResult, ExtensionError> {
        self.extension_view().await.emit_provider(event, ctx).await
    }

    #[cfg(test)]
    async fn emit_continue_after_stop(
        &self,
        ctx: RuntimeContinueAfterStopContext,
    ) -> Result<ContinueAfterStopResult, ExtensionError> {
        self.extension_view()
            .await
            .emit_continue_after_stop(ctx)
            .await
    }

    #[cfg(test)]
    async fn emit_user_message_envelope(
        &self,
        ctx: RuntimeUserMessageEnvelopeContext,
    ) -> Result<UserMessageEnvelopeResult, ExtensionError> {
        self.extension_view()
            .await
            .emit_user_message_envelope(ctx)
            .await
    }

    #[cfg(test)]
    async fn emit_provider_request_error(
        &self,
        ctx: RuntimeProviderRequestErrorContext,
    ) -> Result<ProviderRequestErrorEffect, ExtensionError> {
        self.extension_view()
            .await
            .emit_provider_request_error(ctx)
            .await
    }

    #[cfg(any(test, feature = "testing"))]
    pub async fn emit_lifecycle(
        &self,
        event: LifecycleEvent,
        ctx: RuntimeLifecycleContext,
    ) -> Result<(), ExtensionError> {
        self.extension_view().await.emit_lifecycle(event, ctx).await
    }
}

impl TurnExtensionViewProvider for ExtensionRunner {
    fn turn_extension_view(&self) -> RuntimeTurnExtensionView {
        let view = ExtensionRunner::turn_extension_view(self);
        let tool_catalog: Arc<dyn ToolCatalogProvider> = view.clone();
        let prompt_contributor: Arc<dyn PromptContributor> = view.clone();
        let turn_hooks: Arc<dyn TurnHooks> = view.clone();
        RuntimeTurnExtensionView::new(
            view.generation(),
            tool_catalog,
            prompt_contributor,
            turn_hooks,
        )
    }
}

#[async_trait::async_trait]
impl TurnHooks for ExtensionView {
    async fn transform_tool_input(
        &self,
        ctx: RuntimePreToolUseContext,
    ) -> Result<serde_json::Value, RuntimePortError> {
        ExtensionView::transform_tool_input(self, ctx)
            .await
            .map_err(RuntimePortError::from)
    }

    async fn emit_pre_tool_use(
        &self,
        ctx: RuntimePreToolUseContext,
    ) -> Result<PreToolUseAdmission, RuntimePortError> {
        ExtensionView::emit_pre_tool_use(self, ctx)
            .await
            .map_err(RuntimePortError::from)
    }

    async fn emit_post_tool_use(
        &self,
        ctx: RuntimePostToolUseContext,
    ) -> Result<PostToolUseResult, RuntimePortError> {
        ExtensionView::emit_post_tool_use(self, ctx)
            .await
            .map_err(RuntimePortError::from)
    }

    async fn emit_provider(
        &self,
        event: ProviderEvent,
        ctx: RuntimeProviderContext,
    ) -> Result<ProviderResult, RuntimePortError> {
        ExtensionView::emit_provider(self, event, ctx)
            .await
            .map_err(RuntimePortError::from)
    }

    async fn prepare_provider_request(
        &self,
        ctx: RuntimeProviderContext,
    ) -> Result<ProviderRequestPreparation, RuntimePortError> {
        ExtensionView::prepare_provider_request(self, ctx)
            .await
            .map_err(RuntimePortError::from)
    }

    async fn emit_provider_request_error(
        &self,
        ctx: RuntimeProviderRequestErrorContext,
    ) -> Result<ProviderRequestErrorEffect, RuntimePortError> {
        ExtensionView::emit_provider_request_error(self, ctx)
            .await
            .map_err(RuntimePortError::from)
    }

    async fn acknowledge_provider_request(
        &self,
        ctx: RuntimeProviderSettlementContext,
        acknowledgements: ProviderRequestAcknowledgements,
    ) -> Result<(), RuntimePortError> {
        ExtensionView::acknowledge_provider_request(self, ctx, acknowledgements).await
    }

    async fn collect_pre_compact(
        &self,
        ctx: RuntimePreCompactContext,
    ) -> Result<PreCompactResult, RuntimePortError> {
        ExtensionView::collect_pre_compact(self, ctx)
            .await
            .map_err(RuntimePortError::from)
    }

    async fn notify_post_compact(
        &self,
        ctx: RuntimePostCompactContext,
    ) -> Result<(), RuntimePortError> {
        ExtensionView::notify_post_compact(self, ctx)
            .await
            .map_err(RuntimePortError::from)
    }

    async fn emit_continue_after_stop(
        &self,
        ctx: RuntimeContinueAfterStopContext,
    ) -> Result<ContinueAfterStopResult, RuntimePortError> {
        ExtensionView::emit_continue_after_stop(self, ctx)
            .await
            .map_err(RuntimePortError::from)
    }

    async fn emit_user_message_envelope(
        &self,
        ctx: RuntimeUserMessageEnvelopeContext,
    ) -> Result<UserMessageEnvelopeResult, RuntimePortError> {
        ExtensionView::emit_user_message_envelope(self, ctx)
            .await
            .map_err(RuntimePortError::from)
    }

    async fn emit_lifecycle(
        &self,
        event: LifecycleEvent,
        ctx: RuntimeLifecycleContext,
    ) -> Result<(), RuntimePortError> {
        ExtensionView::emit_lifecycle(self, event, ctx)
            .await
            .map_err(RuntimePortError::from)
    }
}

#[async_trait::async_trait]
impl PromptContributor for ExtensionView {
    async fn collect_prompt_contributions(
        &self,
        ctx: RuntimePromptBuildContext,
    ) -> Result<PromptContributions, RuntimePortError> {
        ExtensionView::collect_prompt_contributions_typed(self, ctx)
            .await
            .map_err(RuntimePortError::from)
    }
}

impl RuntimeSnapshotProvider for ExtensionRunner {
    fn runtime_snapshot_state(&self) -> RuntimeSnapshotState {
        let publication = self.registry.publication.lock();
        if publication.active_writers == 0 {
            RuntimeSnapshotState::Stable(publication.generation)
        } else {
            RuntimeSnapshotState::Updating
        }
    }
}

impl SessionOperationsProvider for ExtensionRunner {
    fn session_ops(&self) -> Option<Arc<dyn SessionOperations>> {
        let ops_ref = self.session_ops_ref();
        let guard = ops_ref.read().unwrap_or_else(|e| e.into_inner());
        guard.clone()
    }
}

#[cfg(test)]
mod tests;
