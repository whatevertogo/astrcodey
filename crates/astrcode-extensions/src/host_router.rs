//! 宿主能力路由 — 唯一实现 `astrcode.*` RPC 与扩展事件发射。

mod capability;
mod context;
mod extension_http;
mod llm;
mod network;
mod path;
mod process;
mod process_handles;
mod session;
mod session_inspect;
mod storage;
mod tool_result;
mod wire;
mod workspace;
mod workspace_patch;

use std::{
    any::Any,
    collections::HashMap,
    future::Future,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use astrcode_core::{
    event::{
        CustomEventAudience, CustomEventData, DurableEventPayload, EventDeliveryReceipt,
        EventPayload, EventSender, LiveEventPayload,
    },
    llm::{LlmProvider, ModelProviderResolver},
    tool::{
        FileObservationStore, SessionOperations, ToolResultArtifactReader,
        access::{HostResource, ResourceAccess, ResourceLease},
    },
    types::EventId,
};
use astrcode_extension_sdk::{
    extension::{
        CustomEventDeclaration, CustomEventDelivery, ExtensionCapability, ExtensionError,
        ExtensionHttpRequest, ExtensionHttpResponse, ExtensionTaskError, ExtensionTasks,
    },
    host::{
        HostOperation,
        internal::{
            HostOp, HostOperationGroup, HostOperationSpec, OutboundNetworkService,
            ValidateHostRequest,
        },
    },
    wire::{ErrorPayload, HostContextRequirement, WireErrorCode},
};
use astrcode_storage::{EventReader, SessionReader};
pub(crate) use capability::supported_operation_catalog;
use serde_json::Value;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;
use wire::wire_payload;

use self::{
    extension_http::ExtensionHttpGroup, llm::LlmGroup, network::NetworkGroup,
    process::ProcessGroup, session::SessionGroup, workspace::WorkspaceGroup,
};

pub(super) const HOST_INVOKE_TIMEOUT: Duration = Duration::from_secs(30);

/// 宿主路由的统一请求/响应载荷：进程内走 `Typed` 零 serde 直传，S5R 子进程边界走 `Json`。
pub(super) enum HostPayload {
    Json(Value),
    Typed(Box<dyn Any + Send>),
}

impl HostPayload {
    pub(super) fn into_request<T: serde::de::DeserializeOwned + Send + 'static>(
        self,
        capability: &str,
    ) -> Result<T, ErrorPayload> {
        match self {
            Self::Typed(boxed) => boxed.downcast::<T>().map(|value| *value).map_err(|_| {
                ErrorPayload::new(
                    WireErrorCode::InvalidInput,
                    format!("invalid typed {capability} request payload"),
                )
            }),
            Self::Json(value) => serde_json::from_value(value).map_err(|error| {
                ErrorPayload::new(
                    WireErrorCode::InvalidInput,
                    format!("invalid {capability} request: {error}"),
                )
            }),
        }
    }

    pub(super) fn from_response<T: serde::Serialize + Send + 'static>(
        output: T,
        typed: bool,
        capability: &str,
    ) -> Result<Self, ErrorPayload> {
        if typed {
            Ok(Self::Typed(Box::new(output)))
        } else {
            serde_json::to_value(output)
                .map(Self::Json)
                .map_err(|error| {
                    ErrorPayload::new(
                        WireErrorCode::SerializationFailed,
                        format!("failed to serialize {capability} response: {error}"),
                    )
                })
        }
    }

    fn into_json(self, capability: &str) -> Result<Value, ErrorPayload> {
        match self {
            Self::Json(value) => Ok(value),
            Self::Typed(_) => Err(ErrorPayload::new(
                WireErrorCode::HostRuntimeFailed,
                format!("internal mismatch: {capability} returned typed payload for JSON call"),
            )),
        }
    }

    fn into_typed(self, capability: &str) -> Result<Box<dyn Any + Send>, ErrorPayload> {
        match self {
            Self::Typed(value) => Ok(value),
            Self::Json(_) => Err(ErrorPayload::new(
                WireErrorCode::HostRuntimeFailed,
                format!("internal mismatch: {capability} returned JSON payload for typed call"),
            )),
        }
    }
}

/// 无返回值宿主操作的统一成功响应。
pub(super) const fn acknowledgement() -> astrcode_extension_sdk::wire::host::Acknowledgement {
    astrcode_extension_sdk::wire::host::Acknowledgement { ok: true }
}

/// 编译期锁死 `Op::Request` 与 `Op::Response` 的单次宿主操作分发管线。
pub(super) async fn dispatch_op<Op, Fut>(
    input: HostPayload,
    handler: impl FnOnce(Op::Request) -> Fut,
) -> Result<HostPayload, ErrorPayload>
where
    Op: HostOp,
    Fut: Future<Output = Result<Op::Response, ErrorPayload>>,
{
    let name = Op::OPERATION.wire_name();
    let typed = matches!(input, HostPayload::Typed(_));
    let request = input.into_request::<Op::Request>(name)?;
    request.validate().map_err(|error| {
        ErrorPayload::new(
            WireErrorCode::InvalidInput,
            format!("invalid {name} request: {error}"),
        )
    })?;
    let output = handler(request).await?;
    HostPayload::from_response(output, typed, name)
}

macro_rules! route_ops {
    (
        $operation:expr, $input:expr, $group:expr,
        $( $variant:ident => $op:ty => $handler:expr ),* $(,)?
    ) => {
        match $operation {
            $(
                HostOperation::$variant => {
                    crate::host_router::dispatch_op::<$op, _>($input, $handler).await
                },
            )*
            _ => Err(crate::host_router::invalid_group_operation($operation, $group)),
        }
    };
    (
        boxed: $operation:expr, $input:expr, $group:expr,
        $( $variant:ident => $op:ty => $handler:expr ),* $(,)?
    ) => {
        match $operation {
            $(
                HostOperation::$variant => {
                    Box::pin(crate::host_router::dispatch_op::<$op, _>($input, $handler)).await
                },
            )*
            _ => Err(crate::host_router::invalid_group_operation($operation, $group)),
        }
    };
}
pub(super) use route_ops;

pub(super) fn io_error(error: impl std::fmt::Display) -> ErrorPayload {
    ErrorPayload::new(WireErrorCode::IoError, error.to_string())
}

pub(super) fn backend_unavailable(message: impl Into<String>) -> ErrorPayload {
    ErrorPayload::new(WireErrorCode::BackendUnavailable, message)
}

/// deadline + 取消的 biased select 包装：取消优先于超时。并发语义（`biased` 顺序、
/// 超时/取消的先后）必须所有调用点一致，故收敛为共享实现。
pub(super) async fn run_until_deadline<F, T, E>(
    operation: F,
    deadline: Instant,
    cancel_token: Option<&CancellationToken>,
    timeout_err: impl FnOnce() -> E,
    cancel_err: impl FnOnce() -> E,
) -> Result<T, E>
where
    F: Future<Output = Result<T, E>>,
{
    let timed = async {
        timeout_at(deadline, operation)
            .await
            .map_err(|_| timeout_err())?
    };
    match cancel_token {
        Some(token) => {
            tokio::select! {
                biased;
                () = token.cancelled() => Err(cancel_err()),
                result = timed => result,
            }
        },
        None => timed.await,
    }
}

pub(super) async fn run_blocking_io<T>(
    operation: impl FnOnce() -> Result<T, ErrorPayload> + Send + 'static,
) -> Result<T, ErrorPayload>
where
    T: Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| {
            ErrorPayload::new(
                WireErrorCode::HostRuntimeFailed,
                format!("blocking host I/O task failed: {error}"),
            )
        })?
}

pub(super) async fn run_blocking_io_to_completion<T>(
    tasks: Option<&ExtensionTasks>,
    name: &'static str,
    operation: impl FnOnce() -> Result<T, ErrorPayload> + Send + 'static,
) -> Result<T, ErrorPayload>
where
    T: Send + 'static,
{
    let tasks = tasks.ok_or_else(|| {
        ErrorPayload::new(
            WireErrorCode::BackendUnavailable,
            "extension task owner is unavailable for persistent host I/O",
        )
    })?;
    tasks
        .run_to_completion(name, run_blocking_io(operation))
        .await
        .map_err(|error| match error {
            ExtensionTaskError::ShuttingDown { .. } => {
                ErrorPayload::new(WireErrorCode::Cancelled, error.to_string())
            },
            ExtensionTaskError::Panicked { .. } | ExtensionTaskError::RuntimeStopped { .. } => {
                ErrorPayload::new(WireErrorCode::HostRuntimeFailed, error.to_string())
            },
        })?
}

fn ensure_invoke_active(ctx: &InvokeContext) -> Result<(), ErrorPayload> {
    if !ctx.generation_gate.is_active() {
        return Err(ErrorPayload::new(
            WireErrorCode::HostNotReady,
            "extension generation is not active",
        ));
    }
    if ctx
        .cancel_token
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        return Err(ErrorPayload::new(
            WireErrorCode::Cancelled,
            "invoke cancelled",
        ));
    }
    Ok(())
}

/// Shared publication gate for calls retained by one extension generation.
#[derive(Clone)]
pub(crate) struct ExtensionGenerationGate(Arc<AtomicBool>);

impl ExtensionGenerationGate {
    pub(crate) fn candidate() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub(crate) fn activate(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(crate) fn deactivate(&self) {
        self.0.store(false, Ordering::Release);
    }

    pub(crate) fn is_active(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl Default for ExtensionGenerationGate {
    fn default() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }
}

/// Host-internal owner identity for one instantiated extension generation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct ExtensionInstanceId(uuid::Uuid);

impl ExtensionInstanceId {
    pub(crate) fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }
}

impl Default for ExtensionInstanceId {
    fn default() -> Self {
        Self::new()
    }
}

/// 单次 guest→host invoke 的运行时上下文。
#[derive(Clone, Default)]
pub(crate) struct InvokeContext {
    pub(crate) extension_id: String,
    pub(crate) extension_instance_id: ExtensionInstanceId,
    pub(crate) session_id: Option<String>,
    /// 当前宿主工具调用 ID；非工具入口不存在该归属。
    pub(crate) tool_call_id: Option<String>,
    pub(crate) session_store_dir: Option<PathBuf>,
    pub(crate) session_ops: Option<Arc<dyn SessionOperations>>,
    /// Session-owned read-before-edit observations used by workspace Host operations.
    pub(crate) file_observation_store: Option<Arc<dyn FileObservationStore>>,
    /// Durable tool-result artifact reader scoped by the current session.
    pub(crate) tool_result_reader: Option<Arc<dyn ToolResultArtifactReader>>,
    /// 操作拥有者固定的 provider 与模型标识；无作用域和启动期调用不存在。
    pub(crate) llm_provider: Option<Arc<dyn LlmProvider>>,
    pub(crate) model_id: Option<String>,
    pub(crate) event_tx: Option<EventSender>,
    pub(crate) event_causation: Option<(EventId, u8)>,
    /// Present only for tool execution; every actual Host operation must fit this lease.
    pub(crate) resource_lease: Option<ResourceLease>,
    /// Tool planning contexts reject every nested Host operation.
    pub(crate) planning: bool,
    pub(crate) working_dir: Option<String>,
    pub(crate) cancel_token: Option<CancellationToken>,
    pub(crate) tasks: Option<ExtensionTasks>,
    pub(crate) event_declarations: HashMap<String, CustomEventDeclaration>,
    pub(crate) declared_capabilities: Vec<ExtensionCapability>,
    pub(crate) generation_gate: ExtensionGenerationGate,
    /// Extension-to-extension HTTP dispatcher bound to the caller's runtime snapshot.
    pub(crate) public_http_dispatcher: Option<Arc<dyn PublicHttpDispatcher>>,
    pub(crate) service_dispatcher: Option<Arc<crate::runner::service::ServiceDispatcher>>,
    pub(crate) service_chain: Vec<ExtensionInstanceId>,
    /// 调用是否来自 handler 上下文（有父调用，可能持有 admission permit)。
    /// 是 `wait_for_result` 死锁防护的唯一判据；后台任务（无父调用）不持有 permit。
    pub(crate) on_peer_io_thread: bool,
}

impl InvokeContext {
    pub(super) fn require_extension_id(&self) -> Result<&str, ErrorPayload> {
        if self.extension_id.is_empty() {
            return Err(ErrorPayload::new(
                WireErrorCode::ContextUnavailable,
                "host operation requires an attributed extension context",
            ));
        }
        astrcode_extension_sdk::manifest::validate_extension_id(&self.extension_id)
            .map_err(|error| ErrorPayload::new(WireErrorCode::InvalidInput, error.to_string()))?;
        Ok(self.extension_id.as_str())
    }

    pub(super) fn require_session_id(
        &self,
        operation: HostOperation,
    ) -> Result<&str, ErrorPayload> {
        self.session_id.as_deref().ok_or_else(|| {
            ErrorPayload::new(
                WireErrorCode::ContextUnavailable,
                format!(
                    "{} requires a session-scoped call context",
                    operation.wire_name()
                ),
            )
        })
    }

    pub(super) fn require_working_dir(
        &self,
        operation: HostOperation,
    ) -> Result<&str, ErrorPayload> {
        self.working_dir.as_deref().ok_or_else(|| {
            ErrorPayload::new(
                WireErrorCode::ContextUnavailable,
                format!(
                    "{} requires a workspace-scoped call context",
                    operation.wire_name()
                ),
            )
        })
    }
}

/// 宿主后端依赖。
#[derive(Default)]
pub struct HostBackends {
    pub default_llm: Option<Arc<dyn LlmProvider>>,
    pub model_resolver: Option<Arc<dyn ModelProviderResolver>>,
    pub event_reader: Option<Arc<dyn EventReader>>,
    pub session_reader: Option<Arc<dyn SessionReader>>,
    pub default_working_dir: Option<String>,
    pub global_store_dir: Option<PathBuf>,
    pub outbound_network: Option<Arc<dyn OutboundNetworkService>>,
}

#[async_trait::async_trait]
pub trait PublicHttpDispatcher: Send + Sync {
    async fn dispatch_public_http(
        &self,
        caller_extension_id: &str,
        request: ExtensionHttpRequest,
    ) -> Result<ExtensionHttpResponse, ExtensionError>;
}

/// 唯一 `astrcode.*` 能力实现。
pub struct HostRouter {
    llm: LlmGroup,
    session: SessionGroup,
    global_store_dir: Option<PathBuf>,
    session_state_writes: context::SessionStateWriteGates,
    workspace: WorkspaceGroup,
    process: ProcessGroup,
    network: NetworkGroup,
    extension_http: ExtensionHttpGroup,
}

impl HostRouter {
    pub fn from_backends(backends: HostBackends) -> Self {
        let HostBackends {
            default_llm,
            model_resolver,
            event_reader,
            session_reader,
            default_working_dir,
            global_store_dir,
            outbound_network,
        } = backends;
        Self {
            llm: LlmGroup::new(default_llm, model_resolver),
            session: SessionGroup::new(event_reader, session_reader),
            global_store_dir,
            session_state_writes: context::SessionStateWriteGates::default(),
            workspace: WorkspaceGroup::new(default_working_dir.clone()),
            process: ProcessGroup::new(default_working_dir),
            network: NetworkGroup::new(outbound_network),
            extension_http: ExtensionHttpGroup::default(),
        }
    }

    fn with_public_http_dispatcher(mut self, dispatcher: Arc<dyn PublicHttpDispatcher>) -> Self {
        self.extension_http.set_dispatcher(dispatcher);
        self
    }

    /// Reports the operations whose concrete backend is usable for this call context.
    /// Authorization remains a separate check against the canonical SDK catalog.
    pub(crate) fn available_operations(&self, ctx: &InvokeContext) -> Vec<HostOperation> {
        capability::available_operations(self, ctx)
    }

    pub(crate) fn outbound_network_service(&self) -> Option<Arc<dyn OutboundNetworkService>> {
        self.network.service()
    }

    /// Drops all transient Host resources owned by a durable session.
    pub(crate) fn cleanup_session_resources(&self, session_id: &str) {
        self.process.cleanup_session(session_id);
    }

    /// Drops all transient Host resources owned by one extension instance.
    pub(crate) fn cleanup_extension_resources(&self, instance_id: ExtensionInstanceId) {
        self.process.cleanup_extension(instance_id);
    }

    async fn invoke_group(
        &self,
        group: HostOperationGroup,
        operation: HostOperation,
        input: HostPayload,
        context: &InvokeContext,
    ) -> Result<HostPayload, ErrorPayload> {
        match group {
            HostOperationGroup::Llm => {
                self.llm
                    .invoke(
                        operation,
                        input,
                        context.llm_provider.as_ref(),
                        context.model_id.as_deref(),
                        context.cancel_token.as_ref(),
                    )
                    .await
            },
            HostOperationGroup::Session => self.session.invoke(operation, input, context).await,
            HostOperationGroup::Context => {
                context::invoke(operation, input, context, &self.session_state_writes).await
            },
            HostOperationGroup::Storage => {
                storage::invoke(
                    operation,
                    input,
                    context,
                    self.global_store_dir.as_deref(),
                    &self.session_state_writes,
                )
                .await
            },
            HostOperationGroup::Workspace => self.workspace.invoke(operation, input, context).await,
            HostOperationGroup::ToolResult => tool_result::invoke(operation, input, context).await,
            HostOperationGroup::Process => self.process.invoke(operation, input, context).await,
            HostOperationGroup::Network => {
                self.network
                    .invoke(operation, input, context.cancel_token.as_ref())
                    .await
            },
            HostOperationGroup::Service => {
                route_ops!(
                    operation,
                    input,
                    HostOperationGroup::Service,
                    ServiceInvoke => astrcode_extension_sdk::host::internal::operations::ServiceInvoke => |request| async move {
                        let dispatcher = context
                            .service_dispatcher
                            .as_ref()
                            .ok_or_else(|| backend_unavailable("service dispatcher is not published"))?;
                        dispatcher.invoke(request, context).await
                    },
                )
            },
            HostOperationGroup::ExtensionHttp => {
                self.extension_http.invoke(operation, input, context).await
            },
        }
    }

    /// Executes one guest-to-host operation on the caller's async task.
    pub(crate) async fn invoke(
        &self,
        cap: &str,
        input: Value,
        ctx: &InvokeContext,
    ) -> Result<Value, ErrorPayload> {
        let spec = capability::lookup(cap)?;
        self.invoke_spec(spec, HostPayload::Json(input), ctx)
            .await?
            .into_json(spec.name)
    }

    /// Executes one already-resolved host operation without string table lookup.
    pub(crate) async fn invoke_operation(
        &self,
        operation: HostOperation,
        input: Value,
        ctx: &InvokeContext,
    ) -> Result<Value, ErrorPayload> {
        let spec = operation.spec();
        self.invoke_spec(spec, HostPayload::Json(input), ctx)
            .await?
            .into_json(spec.name)
    }

    /// Executes one already-resolved host operation with typed in-process request/response
    /// payloads.
    pub(crate) async fn invoke_operation_typed(
        &self,
        operation: HostOperation,
        input: Box<dyn Any + Send>,
        ctx: &InvokeContext,
    ) -> Result<Box<dyn Any + Send>, ErrorPayload> {
        let spec = operation.spec();
        self.invoke_spec(spec, HostPayload::Typed(input), ctx)
            .await?
            .into_typed(spec.name)
    }

    async fn invoke_spec(
        &self,
        spec: &'static HostOperationSpec,
        input: HostPayload,
        ctx: &InvokeContext,
    ) -> Result<HostPayload, ErrorPayload> {
        validate_invoke_spec(spec, ctx)?;

        // Boxing at the group boundary keeps the public invoke future independent of the
        // combined stack size of every backend dispatcher.
        let invoke = Box::pin(self.invoke_group(spec.group, spec.operation, input, ctx));
        // ProcessRunner must observe cancellation so it can terminate the process group and reap
        // the direct child before returning.
        let backend_owns_cancellation = matches!(
            spec.operation,
            HostOperation::ProcessSpawn | HostOperation::ProcessRead
        );
        if spec.cancelable
            && !backend_owns_cancellation
            && let Some(token) = &ctx.cancel_token
        {
            return tokio::select! {
                biased;
                () = token.cancelled() => {
                    Err(ErrorPayload::new(WireErrorCode::Cancelled, "invoke cancelled"))
                },
                output = invoke => output,
            };
        }
        invoke.await
    }

    #[tracing::instrument(
        name = "extension.stream",
        skip(self, input, context),
        fields(capability, extension_id = %context.extension_id)
    )]
    pub(crate) async fn invoke_event_stream(
        &self,
        capability: &str,
        input: Value,
        context: &InvokeContext,
    ) -> Result<astrcode_s5r_runtime::ModelEventStream, ErrorPayload> {
        let spec = capability::lookup(capability)?;
        self.invoke_event_stream_spec(spec, input, context).await
    }

    pub(crate) async fn invoke_operation_stream(
        &self,
        operation: HostOperation,
        input: Value,
        context: &InvokeContext,
    ) -> Result<astrcode_s5r_runtime::ModelEventStream, ErrorPayload> {
        self.invoke_event_stream_spec(operation.spec(), input, context)
            .await
    }

    async fn invoke_event_stream_spec(
        &self,
        spec: &'static HostOperationSpec,
        input: Value,
        context: &InvokeContext,
    ) -> Result<astrcode_s5r_runtime::ModelEventStream, ErrorPayload> {
        validate_invoke_spec(spec, context)?;
        if !spec.supports_stream {
            return Err(ErrorPayload::new(
                WireErrorCode::StreamNotSupported,
                format!("stream not supported for {}", spec.name),
            ));
        }
        match spec.group {
            HostOperationGroup::Llm => {
                self.llm
                    .invoke_event_stream(
                        spec.operation,
                        input,
                        context.llm_provider.as_ref(),
                        context.model_id.as_deref(),
                        context.cancel_token.as_ref(),
                    )
                    .await
            },
            _ => Err(ErrorPayload::new(
                WireErrorCode::InvalidCapabilityRegistry,
                format!("streaming capability {} has no stream handler", spec.name),
            )),
        }
    }
}

fn validate_invoke_spec(
    spec: &'static HostOperationSpec,
    context: &InvokeContext,
) -> Result<(), ErrorPayload> {
    ensure_invoke_active(context)?;
    ensure_not_planning(context)?;
    capability::authorize(spec, &context.declared_capabilities)?;
    ensure_required_context(spec.operation, context)?;
    enforce_static_resource_lease(spec.operation, context)
}

fn ensure_not_planning(ctx: &InvokeContext) -> Result<(), ErrorPayload> {
    if ctx.planning {
        return Err(ErrorPayload::new(
            WireErrorCode::PermissionDenied,
            "Host operations are unavailable during tool planning",
        ));
    }
    Ok(())
}

pub(super) fn enforce_resource_lease(
    operation: HostOperation,
    ctx: &InvokeContext,
    required: &[ResourceAccess],
) -> Result<(), ErrorPayload> {
    let Some(lease) = &ctx.resource_lease else {
        return Ok(());
    };
    if required.iter().all(|access| lease.permits(access)) {
        return Ok(());
    }
    Err(ErrorPayload::new(
        WireErrorCode::PermissionDenied,
        format!(
            "{} exceeds the resource lease for this tool call",
            operation.wire_name()
        ),
    ))
}

fn enforce_static_resource_lease(
    operation: HostOperation,
    ctx: &InvokeContext,
) -> Result<(), ErrorPayload> {
    if ctx.resource_lease.is_none() {
        return Ok(());
    }
    let resource = match operation.spec().group {
        // Workspace and ToolResultRead evaluate their lease right after single-pass request
        // deserialization so `InvalidInput` precedes `PermissionDenied` without double parsing.
        HostOperationGroup::Workspace => return Ok(()),
        HostOperationGroup::Storage => HostResource::Storage,
        HostOperationGroup::ToolResult if operation == HostOperation::ToolResultRead => {
            return Ok(());
        },
        HostOperationGroup::ToolResult => HostResource::ToolResultArtifact,
        HostOperationGroup::Process => HostResource::Process,
        HostOperationGroup::Service => HostResource::ExtensionService,
        HostOperationGroup::Llm => HostResource::Model,
        HostOperationGroup::Session => HostResource::Session,
        HostOperationGroup::Network => HostResource::Network,
        HostOperationGroup::ExtensionHttp => HostResource::ExtensionHttp,
        HostOperationGroup::Context if operation == HostOperation::EventEmit => HostResource::Event,
        HostOperationGroup::Context => HostResource::Session,
    };
    enforce_resource_lease(operation, ctx, &[ResourceAccess::host(resource)])
}

/// Group handlers are only reachable through the spec-driven group dispatch; a mismatch means the
/// catalog and the router disagree, which is a registry bug rather than a guest error.
pub(super) fn invalid_group_operation(
    operation: HostOperation,
    group: HostOperationGroup,
) -> ErrorPayload {
    ErrorPayload::new(
        WireErrorCode::InvalidCapabilityRegistry,
        format!(
            "{} is not a {group:?} host operation",
            operation.wire_name()
        ),
    )
}

fn ensure_required_context(
    operation: HostOperation,
    ctx: &InvokeContext,
) -> Result<(), ErrorPayload> {
    match operation.spec().context {
        HostContextRequirement::None => Ok(()),
        HostContextRequirement::Session => ctx.require_session_id(operation).map(|_| ()),
        HostContextRequirement::Workspace => ctx.require_working_dir(operation).map(|_| ()),
    }
}

pub(super) async fn emit_for_sink_confirmed(
    extension_id: &str,
    declarations: &HashMap<String, CustomEventDeclaration>,
    event_tx: &EventSender,
    event_type: &str,
    schema_version: u32,
    causation: Option<(EventId, u8)>,
    payload: Value,
) -> Result<EventDeliveryReceipt, ExtensionError> {
    let payload = validated_custom_event_payload(
        extension_id,
        declarations,
        event_type,
        schema_version,
        causation,
        payload,
    )?;
    event_tx
        .send_confirmed(payload)
        .await
        .map_err(ExtensionError::from)
}

fn validated_custom_event_payload(
    extension_id: &str,
    declarations: &HashMap<String, CustomEventDeclaration>,
    event_type: &str,
    schema_version: u32,
    causation: Option<(EventId, u8)>,
    payload: Value,
) -> Result<EventPayload, ExtensionError> {
    let delivery = validate_emit(declarations, event_type, schema_version, &payload)?;
    Ok(custom_event_payload(
        extension_id,
        event_type,
        schema_version,
        delivery,
        causation,
        payload,
    ))
}

pub(crate) fn custom_event_payload(
    extension_id: &str,
    event_type: &str,
    schema_version: u32,
    delivery: CustomEventDelivery,
    causation: Option<(EventId, u8)>,
    payload: Value,
) -> EventPayload {
    let (causation_id, cascade_depth) = causation
        .map(|(event_id, depth)| (Some(event_id), depth.saturating_add(1)))
        .unwrap_or((None, 0));
    let audience = match delivery {
        CustomEventDelivery::SessionDurable | CustomEventDelivery::SessionLive => {
            CustomEventAudience::Session
        },
        CustomEventDelivery::GlobalLive => CustomEventAudience::Global,
    };
    let event = CustomEventData {
        extension_id: extension_id.to_owned(),
        event_type: event_type.to_owned(),
        schema_version,
        audience,
        causation_id,
        cascade_depth,
        payload,
    };
    match delivery {
        CustomEventDelivery::SessionDurable => {
            EventPayload::Durable(DurableEventPayload::CustomEvent(event))
        },
        CustomEventDelivery::SessionLive | CustomEventDelivery::GlobalLive => {
            EventPayload::Live(LiveEventPayload::CustomEvent(event))
        },
    }
}

struct BoundedByteCounter {
    written: usize,
    limit: usize,
}

impl std::io::Write for BoundedByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.written = self.written.saturating_add(buf.len());
        if self.written > self.limit {
            return Err(std::io::Error::other("payload byte limit exceeded"));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn validate_emit(
    declarations: &HashMap<String, CustomEventDeclaration>,
    event_type: &str,
    schema_version: u32,
    payload: &Value,
) -> Result<CustomEventDelivery, ExtensionError> {
    let decl = declarations.get(event_type).ok_or_else(|| {
        ExtensionError::Internal(format!("undeclared custom event type: {event_type}"))
    })?;
    if schema_version != decl.schema_version {
        return Err(ExtensionError::Internal(format!(
            "schema_version {schema_version} does not match declared {} for {event_type}",
            decl.schema_version
        )));
    }
    let mut counter = BoundedByteCounter {
        written: 0,
        limit: decl.max_payload_bytes,
    };
    if let Err(error) = serde_json::to_writer(&mut counter, payload) {
        if counter.written > decl.max_payload_bytes && error.is_io() {
            return Err(ExtensionError::Internal(format!(
                "payload exceeds {} bytes for {event_type}",
                decl.max_payload_bytes
            )));
        }
        return Err(ExtensionError::Internal(error.to_string()));
    }
    Ok(decl.delivery)
}

pub(crate) fn decls_to_map(
    decls: &[CustomEventDeclaration],
) -> HashMap<String, CustomEventDeclaration> {
    decls
        .iter()
        .map(|d| (d.event_type.clone(), d.clone()))
        .collect()
}

/// 构造 trusted bundled extensions 与 worker 共用的受限出站网络服务。
pub fn default_outbound_network_service() -> Arc<dyn OutboundNetworkService> {
    Arc::new(network::RestrictedNetworkService::default())
}

pub fn build_host_router_with_public_http_dispatcher(
    backends: HostBackends,
    dispatcher: Arc<dyn PublicHttpDispatcher>,
) -> Arc<HostRouter> {
    Arc::new(HostRouter::from_backends(backends).with_public_http_dispatcher(dispatcher))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };

    use astrcode_core::{
        event::{
            DurableEvent, DurableEventPayload, ParentSessionRef, PersistedSystemPrompt,
            SessionStarted, SystemPromptSource,
        },
        llm::{
            LlmContent, LlmEvent, LlmMessage, LlmProvider, LlmRequest, LlmTokenUsage, ModelLimits,
        },
        tool::{
            CreateRootSessionRequest, CreateSessionRequest, ForkSessionRequest, SessionAccess,
            SessionApiError, SessionDeliveryOutcome, SessionHandle, SessionLifecycleState,
            SessionOperations, SessionReactivation, SessionState, SessionStatus,
            SessionToolSelection, SubmitTurnRequest, SubmitTurnResult,
        },
        types::MessageId,
    };
    use astrcode_extension_sdk::{
        extension::internal::{cancel_extension_tasks, extension_tasks, wait_extension_tasks},
        host::{
            HOST_NETWORK_MAX_BYTES, HOST_NETWORK_MAX_REQUEST_BODY_BYTES,
            HOST_NETWORK_MAX_TIMEOUT_MS, HOST_PROCESS_MAX_TIMEOUT_MS,
            HOST_SESSION_STATE_KEY_MAX_LENGTH, HOST_SESSION_STATE_VALUE_MAX_BYTES,
            HOST_WORKSPACE_MAX_FILE_BYTES, HostLlmChatOutput, HostNetworkRedirectPolicy,
            HostNetworkRequest, HostNetworkResponse, HostProcessRequest, HostWorkspaceGrepRequest,
        },
    };
    use astrcode_storage::{
        EventReader, SessionEventJournal, SessionReader, StorageError,
        in_memory::InMemoryEventStore,
    };
    use futures_util::StreamExt;
    use serde_json::json;
    use tokio::sync::{Barrier, Notify};

    use super::*;

    struct DropProbe(Arc<AtomicBool>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    struct MissingSessionReader;

    #[async_trait::async_trait]
    impl SessionReader for MissingSessionReader {
        async fn session_read_model(
            &self,
            session_id: &astrcode_core::types::SessionId,
        ) -> Result<Arc<astrcode_session_projection::SessionReadModel>, StorageError> {
            Err(StorageError::NotFound(session_id.clone()))
        }

        async fn recycled_session_read_model(
            &self,
            session_id: &astrcode_core::types::SessionId,
        ) -> Result<Arc<astrcode_session_projection::SessionReadModel>, StorageError> {
            Err(StorageError::NotFound(session_id.clone()))
        }

        async fn list_session_summaries(
            &self,
        ) -> Result<Vec<astrcode_session_projection::SessionSummary>, StorageError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persistent_blocking_io_remains_owned_after_the_caller_is_dropped() {
        let tasks = extension_tasks("persistent-io-test");
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let completed = Arc::new(AtomicBool::new(false));
        let completed_in_task = Arc::clone(&completed);
        let caller_tasks = tasks.clone();
        let caller = tokio::spawn(async move {
            run_blocking_io_to_completion(Some(&caller_tasks), "persistent-write", move || {
                started_tx.send(()).expect("signal blocking write start");
                release_rx.recv().expect("release blocking write");
                completed_in_task.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
        });

        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("blocking write should start");
        caller.abort();
        assert!(
            caller
                .await
                .expect_err("caller should be aborted")
                .is_cancelled()
        );

        cancel_extension_tasks(&tasks);
        let draining_tasks = tasks.clone();
        let drain = tokio::spawn(async move {
            wait_extension_tasks(&draining_tasks, Duration::from_millis(20)).await
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!drain.is_finished(), "retirement must wait for host writes");
        assert!(!completed.load(Ordering::SeqCst));

        release_tx.send(()).expect("finish blocking write");
        assert!(drain.await.expect("drain task should not panic"));
        assert!(completed.load(Ordering::SeqCst));
    }

    #[test]
    fn custom_event_emission_requires_the_declared_version_and_payload_bound() {
        let declarations = decls_to_map(&[CustomEventDeclaration {
            event_type: "probe.completed".into(),
            schema_version: 2,
            delivery: CustomEventDelivery::SessionDurable,
            max_payload_bytes: 8,
        }]);

        assert!(validate_emit(&declarations, "probe.completed", 2, &json!({})).is_ok());
        for (event_type, version, payload) in [
            ("probe.completed", 1, json!({})),
            ("probe.completed", 3, json!({})),
            ("probe.completed", 2, json!({ "too": "large" })),
            ("undeclared", 2, json!({})),
        ] {
            assert!(
                validate_emit(&declarations, event_type, version, &payload).is_err(),
                "{event_type} v{version} must be rejected"
            );
        }

        let parent_id = EventId::new("parent-event");
        for (delivery, expected_audience, expected_durable) in [
            (
                CustomEventDelivery::SessionDurable,
                CustomEventAudience::Session,
                true,
            ),
            (
                CustomEventDelivery::SessionLive,
                CustomEventAudience::Session,
                false,
            ),
            (
                CustomEventDelivery::GlobalLive,
                CustomEventAudience::Global,
                false,
            ),
        ] {
            let payload = custom_event_payload(
                "consumer",
                "probe.completed",
                2,
                delivery,
                Some((parent_id.clone(), 3)),
                json!({}),
            );
            let (event, durable) = match payload {
                EventPayload::Durable(DurableEventPayload::CustomEvent(event)) => (event, true),
                EventPayload::Live(LiveEventPayload::CustomEvent(event)) => (event, false),
                _ => panic!("custom-event delivery must produce a custom-event payload"),
            };
            assert_eq!(event.audience, expected_audience);
            assert_eq!(event.causation_id, Some(parent_id.clone()));
            assert_eq!(event.cascade_depth, 4);
            assert_eq!(durable, expected_durable);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_inspect_maps_storage_model_to_wire_contract() {
        let store = Arc::new(InMemoryEventStore::new());
        let session_id = astrcode_core::types::SessionId::new("inspect-session");
        store
            .create_session(DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::SessionStarted(SessionStarted {
                    working_dir: "/workspace".into(),
                    model_id: "test-model".into(),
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
            ))
            .await
            .expect("create session");
        for payload in [
            DurableEventPayload::UserMessage {
                message_id: MessageId::new("user-1"),
                text: "hello".into(),
                attachments: Vec::new(),
                accepted_seq: None,
            },
            DurableEventPayload::AssistantMessage {
                message_id: MessageId::new("assistant-1"),
                text: "world".into(),
                reasoning_content: Some("reasoning".into()),
                thinking_blocks: Vec::new(),
                outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
            },
            DurableEventPayload::TurnEnded {
                reason: astrcode_core::event::TurnEndReason::Completed {
                    finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                },
            },
            DurableEventPayload::TokenUsageRecorded {
                usage: LlmTokenUsage {
                    input_tokens: Some(120),
                    cached_input_tokens: Some(20),
                    output_tokens: Some(30),
                    ..Default::default()
                },
                model_context_window: 8_192,
            },
        ] {
            store
                .append_event(DurableEvent::session(session_id.clone(), payload))
                .await
                .expect("append history event");
        }
        let event_reader: Arc<dyn EventReader> = store.clone();
        let session_reader: Arc<dyn SessionReader> = store;
        let router = HostRouter::from_backends(HostBackends {
            event_reader: Some(event_reader),
            session_reader: Some(session_reader),
            ..Default::default()
        });
        let ctx = InvokeContext {
            extension_id: "memory".into(),
            session_id: Some("inspect-session".into()),
            declared_capabilities: vec![
                ExtensionCapability::SessionHistory,
                ExtensionCapability::SessionInspect,
            ],
            ..Default::default()
        };

        let list = router
            .invoke("astrcode.session.inspect.list", json!({}), &ctx)
            .await
            .expect("list sessions");
        assert_eq!(list["sessions"][0]["session_id"], "inspect-session");

        let model = router
            .invoke(
                "astrcode.session.inspect.read_model",
                json!({ "session_id": "inspect-session" }),
                &ctx,
            )
            .await
            .expect("read session model");
        assert_eq!(model["read_model"]["model_id"], "test-model");
        assert_eq!(model["read_model"]["phase"], "idle");

        let snapshot = router
            .invoke(
                "astrcode.session.inspect.snapshot",
                json!({ "session_id": "inspect-session" }),
                &ctx,
            )
            .await
            .expect("read session snapshot");
        assert_eq!(snapshot["snapshot"]["session_id"], "inspect-session");

        let inspect_messages = router
            .invoke(
                "astrcode.session.inspect.provider_messages",
                json!({ "session_id": "inspect-session" }),
                &ctx,
            )
            .await
            .expect("read provider-visible session messages");
        assert_eq!(inspect_messages["messages"].as_array().unwrap().len(), 2);

        for (capability, input) in [
            (
                "astrcode.session.inspect.list",
                json!({ "unexpected": true }),
            ),
            (
                "astrcode.session.inspect.snapshot",
                json!({ "session_id": "inspect-session", "unexpected": true }),
            ),
            (
                "astrcode.session.inspect.read_model",
                json!({ "session_id": "inspect-session", "unexpected": true }),
            ),
            (
                "astrcode.session.inspect.provider_messages",
                json!({ "session_id": "inspect-session", "unexpected": true }),
            ),
            (
                "astrcode.session.inspect.snapshot",
                json!({ "session_id": "" }),
            ),
            (
                "astrcode.session.inspect.read_model",
                json!({ "session_id": "" }),
            ),
            (
                "astrcode.session.inspect.provider_messages",
                json!({ "session_id": "" }),
            ),
        ] {
            let error = router
                .invoke(capability, input.clone(), &ctx)
                .await
                .expect_err("inspect input must match its published schema");
            assert_eq!(
                error.code_enum(),
                Some(WireErrorCode::InvalidInput),
                "capability: {capability}"
            );
        }

        let history = router
            .invoke(
                "astrcode.session.history.snapshot",
                json!({ "target_session_id": "inspect-session" }),
                &ctx,
            )
            .await
            .expect("read scoped history snapshot");
        assert_eq!(history["lifecycle"], "active");
        assert_eq!(history["read_model"]["model_id"], "test-model");

        let summaries = router
            .invoke("astrcode.session.history.list", json!({}), &ctx)
            .await
            .expect("list session history summaries");
        assert_eq!(summaries["sessions"][0]["session_id"], "inspect-session");
        assert_eq!(summaries["sessions"][0]["latest_cursor"], "4");

        let target = json!({ "target_session_id": "inspect-session" });
        let transcript = router
            .invoke("astrcode.session.history.transcript", target.clone(), &ctx)
            .await
            .expect("read extension-visible transcript");
        assert_eq!(transcript["messages"][0]["message"]["role"], "user");
        assert_eq!(transcript["messages"][1]["message"]["role"], "assistant");

        let provider_messages = router
            .invoke(
                "astrcode.session.history.provider_messages",
                target.clone(),
                &ctx,
            )
            .await
            .expect("read provider-visible history");
        assert_eq!(provider_messages["messages"].as_array().unwrap().len(), 2);

        let usage = router
            .invoke("astrcode.session.history.token_usage", target.clone(), &ctx)
            .await
            .expect("read token usage");
        assert_eq!(usage["usage"]["total_tokens"], 130);
        assert_eq!(usage["usage"]["model_context_window"], 8_192);

        let missing_router = HostRouter::from_backends(HostBackends {
            session_reader: Some(Arc::new(MissingSessionReader)),
            ..Default::default()
        });
        let missing_history = missing_router
            .invoke(
                "astrcode.session.history.snapshot",
                json!({ "target_session_id": "missing-session" }),
                &InvokeContext {
                    extension_id: "memory".into(),
                    session_id: Some("missing-session".into()),
                    declared_capabilities: vec![ExtensionCapability::SessionHistory],
                    ..Default::default()
                },
            )
            .await
            .expect_err("missing recycled history must use the stable not-found code");
        assert_eq!(
            missing_history.code_enum(),
            Some(WireErrorCode::SessionNotFound)
        );

        let missing_attribution = router
            .invoke(
                "astrcode.session.history.transcript",
                target.clone(),
                &InvokeContext {
                    session_id: Some("inspect-session".into()),
                    declared_capabilities: vec![ExtensionCapability::SessionHistory],
                    ..Default::default()
                },
            )
            .await
            .expect_err("history reads require host-owned extension attribution");
        assert_eq!(
            missing_attribution.code_enum(),
            Some(WireErrorCode::ContextUnavailable)
        );
    }

    #[tokio::test]
    async fn workspace_read_stays_within_root_and_enforces_the_size_bound() {
        let directory = tempfile::tempdir().expect("workspace parent");
        let root = directory.path().join("workspace");
        std::fs::create_dir_all(&root).expect("create workspace");
        std::fs::write(root.join("note.txt"), "inside").expect("seed workspace file");
        std::fs::write(
            root.join("huge.bin"),
            vec![b'x'; HOST_WORKSPACE_MAX_FILE_BYTES + 1],
        )
        .expect("seed oversized file");
        let router = HostRouter::from_backends(HostBackends::default());
        let context = InvokeContext {
            working_dir: Some(root.to_string_lossy().into_owned()),
            declared_capabilities: vec![ExtensionCapability::WorkspaceRead],
            ..Default::default()
        };

        let traversal = router
            .invoke(
                "astrcode.workspace.read",
                json!({ "path": "../secret.txt" }),
                &context,
            )
            .await
            .expect_err("parent traversal must be rejected");
        assert_eq!(traversal.code_enum(), Some(WireErrorCode::PermissionDenied));

        let outside = directory.path().join("outside.txt");
        std::fs::write(&outside, "outside").expect("seed outside file");
        let link = root.join("link.txt");
        let linked = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside, &link)
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(&outside, &link)
            }
        };
        if linked.is_ok() {
            let symlink = router
                .invoke(
                    "astrcode.workspace.read",
                    json!({ "path": "link.txt" }),
                    &context,
                )
                .await
                .expect_err("symlink escape must be rejected");
            assert_eq!(symlink.code_enum(), Some(WireErrorCode::PermissionDenied));
        }

        let oversized = router
            .invoke(
                "astrcode.workspace.read",
                json!({ "path": "huge.bin" }),
                &context,
            )
            .await
            .expect_err("oversized file must be rejected");
        assert_eq!(oversized.code_enum(), Some(WireErrorCode::FileTooLarge));

        let allowed = router
            .invoke(
                "astrcode.workspace.read",
                json!({ "path": "note.txt" }),
                &context,
            )
            .await
            .expect("file inside the workspace should be readable");
        assert_eq!(allowed["content"], "inside");
    }

    #[tokio::test]
    async fn bounded_io_contracts_reject_unknown_fields() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("edit.txt"), "old value").expect("seed workspace");
        let router = HostRouter::from_backends(HostBackends {
            default_working_dir: Some(workspace.path().to_string_lossy().into_owned()),
            ..Default::default()
        });
        let ctx = InvokeContext {
            tasks: Some(extension_tasks("strict-input-test")),
            working_dir: Some(workspace.path().to_string_lossy().into_owned()),
            declared_capabilities: vec![
                ExtensionCapability::WorkspaceRead,
                ExtensionCapability::WorkspaceWrite,
                ExtensionCapability::NetworkClient,
                ExtensionCapability::ProcessSpawn,
            ],
            ..Default::default()
        };
        let cases = [
            (
                "astrcode.process.spawn",
                json!({ "command": "rustc", "timeot_ms": 1 }),
            ),
            (
                "astrcode.network.client",
                json!({ "url": "https://example.com", "timeot_ms": 1 }),
            ),
            (
                "astrcode.workspace.read",
                json!({ "path": "edit.txt", "max_btyes": 1 }),
            ),
            (
                "astrcode.workspace.write",
                json!({ "path": "new.txt", "content": "new", "contnet": "typo" }),
            ),
            (
                "astrcode.workspace.edit",
                json!({
                    "path": "edit.txt",
                    "old_text": "old",
                    "new_text": "new",
                    "replaceAll": true
                }),
            ),
            (
                "astrcode.workspace.list",
                json!({ "path": ".", "detph": 2 }),
            ),
            (
                "astrcode.workspace.grep",
                json!({ "pattern": "old", "max_macthes": 1 }),
            ),
            (
                "astrcode.workspace.glob",
                json!({ "pattern": "*.txt", "includeIgnored": true }),
            ),
        ];

        for (operation, input) in cases {
            let error = router
                .invoke(operation, input.clone(), &ctx)
                .await
                .expect_err("unknown request fields must be rejected");
            assert_eq!(
                error.code_enum(),
                Some(WireErrorCode::InvalidInput),
                "{operation}"
            );
            assert!(
                error.message.contains("unknown field"),
                "{operation}: {}",
                error.message
            );
        }

        let process_with_nulls: HostProcessRequest = serde_json::from_value(json!({
            "command": "rustc",
            "cwd": null,
            "stdin": null,
            "timeout_ms": null
        }))
        .expect("process options accept explicit null");
        assert_eq!(process_with_nulls.cwd, None);
        assert_eq!(process_with_nulls.stdin, None);
        assert_eq!(process_with_nulls.timeout_ms, None);
        let canonical_process =
            serde_json::to_value(&process_with_nulls).expect("serialize process request");
        for property in ["cwd", "stdin", "timeout_ms"] {
            assert!(canonical_process.get(property).is_none());
        }
        assert_eq!(
            serde_json::from_value::<HostProcessRequest>(canonical_process)
                .expect("deserialize canonical process request"),
            process_with_nulls
        );

        let grep_with_nulls: HostWorkspaceGrepRequest = serde_json::from_value(json!({
            "pattern": "needle",
            "path": null,
            "max_matches": null,
            "max_bytes": null,
            "max_line_chars": null
        }))
        .expect("workspace grep options accept explicit null");
        assert_eq!(grep_with_nulls.path, None);
        assert_eq!(grep_with_nulls.max_matches, None);
        assert_eq!(grep_with_nulls.max_bytes, None);
        assert_eq!(grep_with_nulls.max_line_chars, None);
        let canonical_grep =
            serde_json::to_value(&grep_with_nulls).expect("serialize workspace grep request");
        for property in ["path", "max_matches", "max_bytes", "max_line_chars"] {
            assert!(canonical_grep.get(property).is_none());
        }
        assert_eq!(
            serde_json::from_value::<HostWorkspaceGrepRequest>(canonical_grep)
                .expect("deserialize canonical workspace grep request"),
            grep_with_nulls
        );

        for timeout_ms in [0, HOST_PROCESS_MAX_TIMEOUT_MS + 1] {
            let error = router
                .invoke(
                    "astrcode.process.spawn",
                    json!({ "command": "rustc", "timeout_ms": timeout_ms }),
                    &ctx,
                )
                .await
                .expect_err("out-of-range process timeouts must be rejected");
            assert_eq!(
                error.code_enum(),
                Some(WireErrorCode::InvalidInput),
                "timeout_ms={timeout_ms}"
            );
        }

        assert!(!workspace.path().join("new.txt").exists());
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("edit.txt")).expect("read workspace"),
            "old value"
        );
    }

    #[tokio::test]
    async fn tool_resource_lease_rejects_actual_access_outside_the_approved_plan() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join(".env"), "approved").expect("seed approved");
        std::fs::write(workspace.path().join("other.txt"), "other").expect("seed other");
        let root = workspace.path().to_string_lossy().into_owned();
        let lease = ResourceLease::from_plan(&astrcode_core::tool::access::ToolPlan::new([
            ResourceAccess::read_file(workspace.path().join(".env")),
        ]));
        let router = HostRouter::from_backends(HostBackends {
            default_working_dir: Some(root.clone()),
            ..Default::default()
        });
        let ctx = InvokeContext {
            extension_id: "astrcode-coding".into(),
            working_dir: Some(root),
            declared_capabilities: vec![
                ExtensionCapability::WorkspaceRead,
                ExtensionCapability::WorkspaceSensitivePaths,
                ExtensionCapability::ProcessSpawn,
            ],
            resource_lease: Some(lease),
            ..Default::default()
        };

        let approved = router
            .invoke("astrcode.workspace.read", json!({"path": ".env"}), &ctx)
            .await
            .expect("approved read");
        assert_eq!(approved["content"], "approved");

        let untrusted = InvokeContext {
            extension_id: "third-party".into(),
            declared_capabilities: vec![
                ExtensionCapability::WorkspaceRead,
                ExtensionCapability::ProcessSpawn,
            ],
            ..ctx.clone()
        };
        let error = router
            .invoke(
                "astrcode.workspace.read",
                json!({"path": ".env"}),
                &untrusted,
            )
            .await
            .expect_err("missing workspace_sensitive_paths capability must not bypass protection");
        assert_eq!(error.code_enum(), Some(WireErrorCode::PermissionDenied));

        for (operation, input) in [
            ("astrcode.workspace.read", json!({"path": "other.txt"})),
            (
                "astrcode.process.spawn",
                json!({"command": "echo", "args": ["bypass"]}),
            ),
        ] {
            let error = router
                .invoke(operation, input, &ctx)
                .await
                .expect_err("actual access outside lease must fail");
            assert_eq!(error.code_enum(), Some(WireErrorCode::PermissionDenied));
        }

        let planning = InvokeContext {
            planning: true,
            ..ctx
        };
        let error = router
            .invoke(
                "astrcode.workspace.read",
                json!({"path": ".env"}),
                &planning,
            )
            .await
            .expect_err("planning cannot call Host operations");
        assert_eq!(error.code_enum(), Some(WireErrorCode::PermissionDenied));
    }

    #[tokio::test]
    async fn network_registry_preserves_rich_binary_request_and_structured_authorization() {
        let network = Arc::new(FakeOutboundNetwork::default());
        let router = HostRouter::from_backends(HostBackends {
            outbound_network: Some(network.clone()),
            ..Default::default()
        });
        let mut request = HostNetworkRequest::get("https://example.com/start");
        request.method = "POST".into();
        request.headers.insert("x-test".into(), "typed".into());
        request.body = vec![0, 255, 1];
        request.max_bytes = HOST_NETWORK_MAX_BYTES;
        request.timeout_ms = 55_000;
        request.redirect_policy = HostNetworkRedirectPolicy::Manual;
        let request = serde_json::to_value(&request).expect("serialize network request");
        let allowed = InvokeContext {
            declared_capabilities: vec![ExtensionCapability::NetworkClient],
            ..Default::default()
        };

        let response = router
            .invoke("astrcode.network.client", request.clone(), &allowed)
            .await
            .expect("declared network capability");
        let response = serde_json::from_value::<HostNetworkResponse>(response)
            .expect("deserialize binary network response");
        assert_eq!(response.final_url, "https://example.com/final");
        assert_eq!(response.body, vec![255, 0, 1]);
        assert_eq!(network.calls.load(Ordering::SeqCst), 1);
        {
            let captured = network.request.lock().expect("network request");
            let captured = captured.as_ref().expect("captured request");
            assert_eq!(captured.method, "POST");
            assert_eq!(captured.headers["x-test"], "typed");
            assert_eq!(captured.body, vec![0, 255, 1]);
            assert_eq!(captured.max_bytes, HOST_NETWORK_MAX_BYTES);
            assert_eq!(captured.timeout_ms, 55_000);
            assert_eq!(
                captured.redirect_policy,
                astrcode_extension_sdk::host::internal::NetworkRedirectPolicy::Manual
            );
        }

        for invalid in [
            HostNetworkRequest {
                max_bytes: HOST_NETWORK_MAX_BYTES + 1,
                ..HostNetworkRequest::get("https://example.com")
            },
            HostNetworkRequest {
                timeout_ms: 0,
                ..HostNetworkRequest::get("https://example.com")
            },
            HostNetworkRequest {
                timeout_ms: HOST_NETWORK_MAX_TIMEOUT_MS + 1,
                ..HostNetworkRequest::get("https://example.com")
            },
        ] {
            let error = router
                .invoke(
                    "astrcode.network.client",
                    serde_json::to_value(&invalid).expect("serialize invalid request"),
                    &allowed,
                )
                .await
                .expect_err("network bounds must match the published schema");
            assert_eq!(error.code_enum(), Some(WireErrorCode::InvalidInput));
        }

        let oversized_body = "AAAA".repeat(HOST_NETWORK_MAX_REQUEST_BODY_BYTES / 3 + 1);
        let error = router
            .invoke(
                "astrcode.network.client",
                json!({ "url": "https://example.com", "body": oversized_body }),
                &allowed,
            )
            .await
            .expect_err("oversized outbound body must be rejected before the network service");
        assert_eq!(error.code_enum(), Some(WireErrorCode::InvalidInput));
        assert_eq!(network.calls.load(Ordering::SeqCst), 1);

        let denied = router
            .invoke(
                "astrcode.network.client",
                request.clone(),
                &InvokeContext::default(),
            )
            .await
            .expect_err("missing network grant");
        assert_eq!(denied.code_enum(), Some(WireErrorCode::PermissionDenied));
        assert_eq!(network.calls.load(Ordering::SeqCst), 1);

        let unknown = router
            .invoke("astrcode.network.unknown", json!({}), &allowed)
            .await
            .expect_err("unknown capability");
        assert_eq!(unknown.code_enum(), Some(WireErrorCode::UnknownCapability));
    }

    #[tokio::test]
    async fn session_state_api_is_capability_free_strict_and_collision_safe() {
        let router = Arc::new(HostRouter::from_backends(HostBackends::default()));
        let temp = tempfile::tempdir().expect("tempdir");
        let ctx = InvokeContext {
            extension_id: "stateful-test".into(),
            session_id: Some("stateful-test-session".into()),
            session_store_dir: Some(temp.path().to_path_buf()),
            tasks: Some(extension_tasks("stateful-test")),
            declared_capabilities: Vec::new(),
            ..Default::default()
        };

        router
            .invoke(
                "astrcode.session.state.write",
                json!({ "key": "goal", "content": "active" }),
                &ctx,
            )
            .await
            .expect("write state without capability");
        let read = router
            .invoke(
                "astrcode.session.state.read",
                json!({ "key": "goal" }),
                &ctx,
            )
            .await
            .expect("read state without capability");

        assert_eq!(read["content"], "active");

        let missing = router
            .invoke(
                "astrcode.session.state.read",
                json!({ "key": "missing" }),
                &ctx,
            )
            .await
            .expect("read missing state");
        assert!(missing["content"].is_null());

        router
            .invoke(
                "astrcode.session.state.write",
                json!({ "key": "empty", "content": "" }),
                &ctx,
            )
            .await
            .expect("write empty state");
        let empty = router
            .invoke(
                "astrcode.session.state.read",
                json!({ "key": "empty" }),
                &ctx,
            )
            .await
            .expect("read stored empty state");
        assert_eq!(empty["content"], "");

        let concurrent_values = [
            "alpha".repeat(8_192),
            "bravo".repeat(8_192),
            "charlie".repeat(8_192),
        ];
        let start = Arc::new(Barrier::new(concurrent_values.len()));
        let writes = concurrent_values
            .iter()
            .cloned()
            .map(|content| {
                let router = Arc::clone(&router);
                let ctx = ctx.clone();
                let start = Arc::clone(&start);
                tokio::spawn(async move {
                    start.wait().await;
                    router
                        .invoke(
                            "astrcode.session.state.write",
                            json!({ "key": "concurrent", "content": content }),
                            &ctx,
                        )
                        .await
                })
            })
            .collect::<Vec<_>>();
        for write in writes {
            write
                .await
                .expect("concurrent state writer should not panic")
                .expect("concurrent state write");
        }
        let concurrent = router
            .invoke(
                "astrcode.session.state.read",
                json!({ "key": "concurrent" }),
                &ctx,
            )
            .await
            .expect("read concurrently written state");
        let concurrent = concurrent["content"]
            .as_str()
            .expect("state content should be a string");
        assert!(
            concurrent_values.iter().any(|value| value == concurrent),
            "concurrent writes must leave one complete value"
        );

        let failed_target = temp
            .path()
            .join("extension_data/stateful-test/failed-replacement");
        std::fs::create_dir_all(&failed_target).expect("create occupied state target");
        let old_value = failed_target.join("old-value");
        std::fs::write(&old_value, "preserved").expect("write old state marker");
        let error = router
            .invoke(
                "astrcode.session.state.write",
                json!({ "key": "failed-replacement", "content": "replacement" }),
                &ctx,
            )
            .await
            .expect_err("replacing a directory with state must fail");
        assert_eq!(error.code_enum(), Some(WireErrorCode::IoError));
        assert_eq!(
            std::fs::read_to_string(old_value).expect("read preserved state marker"),
            "preserved"
        );
        assert!(
            std::fs::read_dir(failed_target.parent().expect("state parent"))
                .expect("read state directory")
                .filter_map(Result::ok)
                .all(|entry| !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".astrcode-write-")),
            "failed replacement must clean up its temporary file"
        );

        for (capability, input) in [
            ("astrcode.session.state.write", json!({ "key": "missing" })),
            (
                "astrcode.session.state.write",
                json!({ "key": "goal", "content": "hidden", "unexpected": true }),
            ),
            (
                "astrcode.session.state.read",
                json!({ "key": "goal", "unexpected": true }),
            ),
            (
                "astrcode.session.state.write",
                json!({ "key": "a/b", "content": "collision" }),
            ),
            (
                "astrcode.session.state.write",
                json!({ "key": "..", "content": "escape" }),
            ),
            (
                "astrcode.session.state.write",
                json!({
                    "key": "x".repeat(HOST_SESSION_STATE_KEY_MAX_LENGTH + 1),
                    "content": "oversized"
                }),
            ),
            (
                "astrcode.session.state.write",
                json!({
                    "key": "goal",
                    "content": "x".repeat(HOST_SESSION_STATE_VALUE_MAX_BYTES + 1)
                }),
            ),
        ] {
            let error = router
                .invoke(capability, input.clone(), &ctx)
                .await
                .expect_err("invalid state contract must be rejected");
            assert_eq!(
                error.code_enum(),
                Some(WireErrorCode::InvalidInput),
                "input: {input}"
            );
        }

        router
            .invoke(
                "astrcode.session.state.write",
                json!({ "key": "a_b", "content": "distinct" }),
                &ctx,
            )
            .await
            .expect("valid normalized-looking key");
        let distinct = router
            .invoke("astrcode.session.state.read", json!({ "key": "a_b" }), &ctx)
            .await
            .expect("read valid key");
        assert_eq!(distinct["content"], "distinct");

        let unchanged = router
            .invoke(
                "astrcode.session.state.read",
                json!({ "key": "goal" }),
                &ctx,
            )
            .await
            .expect("oversized write must not replace existing state");
        assert_eq!(unchanged["content"], "active");

        let persisted_path = temp
            .path()
            .join("extension_data/stateful-test/oversized-existing");
        std::fs::write(
            persisted_path,
            vec![b'x'; HOST_SESSION_STATE_VALUE_MAX_BYTES + 1],
        )
        .expect("write oversized pre-existing state");
        let error = router
            .invoke(
                "astrcode.session.state.read",
                json!({ "key": "oversized-existing" }),
                &ctx,
            )
            .await
            .expect_err("persisted state must be revalidated at the read boundary");
        assert_eq!(error.code_enum(), Some(WireErrorCode::StateTooLarge));
    }

    #[tokio::test]
    async fn invoke_rejects_precancelled_token() {
        let router = HostRouter::from_backends(HostBackends::default());
        let token = CancellationToken::new();
        token.cancel();
        let ctx = InvokeContext {
            cancel_token: Some(token),
            declared_capabilities: vec![ExtensionCapability::WorkspaceRead],
            working_dir: Some("/tmp".into()),
            ..Default::default()
        };
        let err = router
            .invoke("astrcode.workspace.read", json!({ "path": "x" }), &ctx)
            .await
            .unwrap_err();
        assert_eq!(err.code_enum(), Some(WireErrorCode::Cancelled));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn invoke_cancellation_terminates_process_group() {
        let workspace = tempfile::tempdir().expect("workspace");
        let heartbeat = workspace.path().join("heartbeat");
        let router = Arc::new(HostRouter::from_backends(HostBackends {
            default_working_dir: Some(workspace.path().to_string_lossy().into_owned()),
            ..Default::default()
        }));
        let cancel_token = CancellationToken::new();
        let ctx = InvokeContext {
            cancel_token: Some(cancel_token.clone()),
            working_dir: Some(workspace.path().to_string_lossy().into_owned()),
            declared_capabilities: vec![ExtensionCapability::ProcessSpawn],
            ..Default::default()
        };
        let invocation = tokio::spawn(async move {
            router
                .invoke(
                    "astrcode.process.spawn",
                    json!({
                        "command": "/bin/sh",
                        "args": [
                            "-c",
                            "while :; do printf x >> heartbeat; sleep 0.05; done & wait"
                        ],
                        "timeout_ms": 10_000
                    }),
                    &ctx,
                )
                .await
        });

        let heartbeat_started = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if matches!(
                    tokio::fs::metadata(&heartbeat).await,
                    Ok(metadata) if metadata.len() > 0
                ) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        cancel_token.cancel();
        let error = tokio::time::timeout(Duration::from_secs(5), invocation)
            .await
            .expect("cancelled host invoke should finish")
            .expect("host invoke task should not panic")
            .expect_err("process invoke should be cancelled");
        assert_eq!(error.code_enum(), Some(WireErrorCode::Cancelled));
        heartbeat_started.expect("descendant process should start before cancellation");

        tokio::time::sleep(Duration::from_millis(150)).await;
        let settled_len = tokio::fs::metadata(&heartbeat)
            .await
            .expect("heartbeat after cancellation")
            .len();
        tokio::time::sleep(Duration::from_millis(250)).await;
        let final_len = tokio::fs::metadata(&heartbeat)
            .await
            .expect("heartbeat remains inspectable")
            .len();
        assert_eq!(
            final_len, settled_len,
            "descendant process kept running after host invoke cancellation"
        );
    }

    #[tokio::test]
    async fn invoke_session_submit_rejects_wait_for_result_on_peer_io_thread() {
        let router = HostRouter::from_backends(HostBackends::default());
        let ctx = InvokeContext {
            declared_capabilities: vec![ExtensionCapability::SessionControl],
            session_id: Some("parent".into()),
            on_peer_io_thread: true,
            ..Default::default()
        };
        let err = router
            .invoke(
                "astrcode.session.control.submit_turn",
                json!({
                    "target_session_id": "child",
                    "user_prompt": "hello",
                    "wait_for_result": true
                }),
                &ctx,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code_enum(), Some(WireErrorCode::InvalidRequest));

        let root_ctx = InvokeContext {
            extension_id: "test-extension".into(),
            declared_capabilities: vec![ExtensionCapability::InputDelivery],
            on_peer_io_thread: true,
            ..Default::default()
        };
        let err = router
            .invoke(
                "astrcode.session.root.submit_turn",
                json!({
                    "target_session_id": "root",
                    "user_prompt": "hello",
                    "wait_for_result": true
                }),
                &root_ctx,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code_enum(), Some(WireErrorCode::InvalidRequest));
    }

    #[tokio::test]
    async fn invoke_root_submit_allows_wait_for_result_without_parent_invoke() {
        let store = Arc::new(InMemoryEventStore::new());
        seed_session(&store, "owned-root", None, Some("channel-a")).await;
        let session_reader: Arc<dyn SessionReader> = store;
        let router = HostRouter::from_backends(HostBackends {
            session_reader: Some(session_reader),
            ..Default::default()
        });
        let ops = Arc::new(CapturingSessionOps::default());
        // 无父调用的后台上下文:无 session/working_dir,不持有 admission permit。
        let ctx = InvokeContext {
            extension_id: "channel-a".into(),
            session_ops: Some(ops.clone()),
            declared_capabilities: vec![ExtensionCapability::InputDelivery],
            on_peer_io_thread: false,
            ..Default::default()
        };

        let output = router
            .invoke(
                "astrcode.session.root.submit_turn",
                json!({
                    "target_session_id": "owned-root",
                    "user_prompt": "hello",
                    "wait_for_result": true
                }),
                &ctx,
            )
            .await
            .expect("background root submit may wait for the result");
        assert_eq!(output["status"], "completed");
        assert_eq!(output["content"], "done");
    }

    #[tokio::test]
    async fn invoke_root_submit_returns_turn_failure_details_to_the_caller() {
        let store = Arc::new(InMemoryEventStore::new());
        seed_session(&store, "owned-root", None, Some("channel-a")).await;
        let session_reader: Arc<dyn SessionReader> = store;
        let router = HostRouter::from_backends(HostBackends {
            session_reader: Some(session_reader),
            ..Default::default()
        });
        let ops = Arc::new(CapturingSessionOps::default());
        let ctx = InvokeContext {
            extension_id: "channel-a".into(),
            session_ops: Some(ops),
            declared_capabilities: vec![ExtensionCapability::InputDelivery],
            on_peer_io_thread: false,
            ..Default::default()
        };

        // wait_for_result 的 turn 失败时,失败详情随错误响应返回,调用方无需刮内部日志。
        let err = router
            .invoke(
                "astrcode.session.root.submit_turn",
                json!({
                    "target_session_id": "owned-root",
                    "user_prompt": "fail",
                    "wait_for_result": true
                }),
                &ctx,
            )
            .await
            .expect_err("failed turn must surface as an error response");
        assert_eq!(err.code_enum(), Some(WireErrorCode::InternalError));
        assert!(
            err.message.contains("quota exhausted"),
            "turn failure detail must reach the caller: {err:?}"
        );
    }

    #[tokio::test]
    async fn invoke_session_create_forwards_tool_selection() {
        let router = HostRouter::from_backends(HostBackends::default());
        let ops = Arc::new(CapturingSessionOps::default());
        let ctx = InvokeContext {
            extension_id: "test-extension".into(),
            session_id: Some("parent".into()),
            session_ops: Some(ops.clone()),
            declared_capabilities: vec![ExtensionCapability::SessionControl],
            ..Default::default()
        };

        let output = router
            .invoke(
                "astrcode.session.control.create",
                json!({
                    "name": "worker",
                    "tool_selection": {
                        "mode": "all",
                        "except": ["agent"]
                    }
                }),
                &ctx,
            )
            .await
            .expect("create child session");

        assert_eq!(output["session_id"], "child-1");
        {
            let requests = ops.creates.lock().expect("creates lock");
            assert_eq!(requests.len(), 1);
            assert!(requests[0].tool_call_id.is_none());
            assert_eq!(
                requests[0].tool_selection,
                Some(SessionToolSelection::All {
                    except: vec!["agent".into()]
                })
            );
        }

        let empty_output = router
            .invoke(
                "astrcode.session.control.create",
                json!({
                    "name": "worker-empty",
                    "tool_selection": {
                        "mode": "only",
                        "names": []
                    }
                }),
                &ctx,
            )
            .await
            .expect("create child session without tools");
        assert_eq!(empty_output["session_id"], "child-2");
        let requests = ops.creates.lock().expect("creates lock");
        assert_eq!(
            requests[1].tool_selection,
            Some(SessionToolSelection::Only { names: Vec::new() })
        );
    }

    #[tokio::test]
    async fn invoke_session_control_uses_host_tool_call_provenance() {
        let router = HostRouter::from_backends(HostBackends::default());
        let ops = Arc::new(CapturingSessionOps::default());
        let ctx = InvokeContext {
            extension_id: "test-extension".into(),
            session_id: Some("parent".into()),
            tool_call_id: Some("host-call".into()),
            session_ops: Some(ops.clone()),
            declared_capabilities: vec![ExtensionCapability::SessionControl],
            ..Default::default()
        };

        router
            .invoke(
                "astrcode.session.control.create",
                json!({ "name": "worker" }),
                &ctx,
            )
            .await
            .expect("create child session");
        router
            .invoke(
                "astrcode.session.control.submit_turn",
                json!({
                    "target_session_id": "child-1",
                    "user_prompt": "run",
                    "wait_for_result": false
                }),
                &ctx,
            )
            .await
            .expect("submit child turn");

        assert_eq!(
            ops.creates.lock().expect("creates lock")[0]
                .tool_call_id
                .as_deref(),
            Some("host-call")
        );
        assert_eq!(
            ops.submits.lock().expect("submits lock")[0]
                .tool_call_id
                .as_deref(),
            Some("host-call")
        );

        for (operation, input) in [
            (
                "astrcode.session.control.create",
                json!({ "name": "spoofed", "tool_call_id": "guest-call" }),
            ),
            (
                "astrcode.session.control.submit_turn",
                json!({
                    "target_session_id": "child-1",
                    "user_prompt": "spoofed",
                    "wait_for_result": false,
                    "tool_call_id": "guest-call"
                }),
            ),
        ] {
            let error = router
                .invoke(operation, input.clone(), &ctx)
                .await
                .expect_err("guest tool_call_id must be rejected");
            assert_eq!(
                error.code_enum(),
                Some(WireErrorCode::InvalidInput),
                "{operation}"
            );
        }
    }

    #[tokio::test]
    async fn invoke_session_configure_tools_validates_and_canonicalizes_selection() {
        let router = HostRouter::from_backends(HostBackends::default());
        let ops = Arc::new(CapturingSessionOps::default());
        let ctx = InvokeContext {
            session_id: Some("parent".into()),
            session_ops: Some(ops.clone()),
            declared_capabilities: vec![ExtensionCapability::SessionControl],
            ..Default::default()
        };

        let output = router
            .invoke(
                "astrcode.session.control.configure_tools",
                json!({
                    "session_id": "child",
                    "selection": {
                        "mode": "only",
                        "names": ["write", " read ", "write"]
                    }
                }),
                &ctx,
            )
            .await
            .expect("configure session tools");

        assert_eq!(
            output["selection"],
            json!({ "mode": "only", "names": ["read", "write"] })
        );
        assert_eq!(
            ops.tool_configurations
                .lock()
                .expect("tool configurations")
                .as_slice(),
            &[(
                "parent".into(),
                "child".into(),
                SessionToolSelection::Only {
                    names: vec!["read".into(), "write".into()]
                }
            )]
        );

        let error = router
            .invoke(
                "astrcode.session.control.configure_tools",
                json!({
                    "session_id": "child",
                    "selection": {
                        "mode": "only",
                        "names": ["read"],
                        "except": ["write"]
                    }
                }),
                &ctx,
            )
            .await
            .expect_err("cross-variant fields must be rejected");
        assert_eq!(error.code_enum(), Some(WireErrorCode::InvalidInput));
    }

    #[tokio::test]
    async fn invoke_session_delivery_apis_return_delivery_outcomes() {
        let router = HostRouter::from_backends(HostBackends::default());
        let ctx = InvokeContext {
            session_id: Some("parent".into()),
            session_ops: Some(Arc::new(CapturingSessionOps::default())),
            declared_capabilities: vec![ExtensionCapability::SessionControl],
            ..Default::default()
        };
        let input = json!({
            "target_session_id": "child",
            "content": "continue"
        });

        let injected = router
            .invoke(
                "astrcode.session.control.inject_or_start",
                input.clone(),
                &ctx,
            )
            .await
            .expect("inject session input");
        assert_eq!(injected["status"], "injected");
        assert_eq!(injected["turn_id"], "turn-injected");

        let queued = router
            .invoke(
                "astrcode.session.control.queue_or_start",
                input.clone(),
                &ctx,
            )
            .await
            .expect("queue session input");
        assert_eq!(queued, json!({ "status": "queued", "queue_len": 1 }));

        let deferred = router
            .invoke("astrcode.session.control.defer_context", input, &ctx)
            .await
            .expect("defer session input");
        assert_eq!(
            deferred,
            json!({ "status": "injected", "turn_id": "turn-deferred" })
        );

        let unauthorized = InvokeContext {
            declared_capabilities: Vec::new(),
            ..ctx
        };
        for capability in [
            "astrcode.session.control.queue_or_start",
            "astrcode.session.control.defer_context",
        ] {
            let error = router
                .invoke(
                    capability,
                    json!({ "target_session_id": "child", "content": "continue" }),
                    &unauthorized,
                )
                .await
                .expect_err("session_control operations require the declared capability");
            assert_eq!(error.code_enum(), Some(WireErrorCode::PermissionDenied));
        }
    }

    #[tokio::test]
    async fn invoke_session_lifecycle_apis_forward_scoped_target() {
        let router = HostRouter::from_backends(HostBackends::default());
        let ops = Arc::new(CapturingSessionOps::default());
        let ctx = InvokeContext {
            session_id: Some("parent".into()),
            session_ops: Some(ops.clone()),
            declared_capabilities: vec![ExtensionCapability::SessionControl],
            ..Default::default()
        };
        let input = json!({ "target_session_id": "child" });

        let state = router
            .invoke("astrcode.session.control.state", input.clone(), &ctx)
            .await
            .expect("read lifecycle state");
        assert_eq!(state["lifecycle"], "recycled");
        assert_eq!(state["message_count"], 2);

        let reactivation = router
            .invoke("astrcode.session.control.reactivate", input.clone(), &ctx)
            .await
            .expect("reactivate session");
        assert_eq!(reactivation["session_id"], "child");
        assert_eq!(reactivation["reactivated"], true);

        let cancellation = router
            .invoke("astrcode.session.control.cancel_turn", input.clone(), &ctx)
            .await
            .expect("cancel active turn");
        assert_eq!(cancellation, json!({ "cancelled": true }));

        for invalid in [
            json!({ "session_id": "child" }),
            json!({ "target_session_id": "child", "unexpected": true }),
        ] {
            let error = router
                .invoke(
                    "astrcode.session.control.cancel_turn",
                    invalid.clone(),
                    &ctx,
                )
                .await
                .expect_err("cancel_turn must enforce its strict request schema");
            assert_eq!(error.code_enum(), Some(WireErrorCode::InvalidInput));
        }
        assert_eq!(
            ops.lifecycle_calls
                .lock()
                .expect("lifecycle calls")
                .as_slice(),
            &[
                ("state".into(), "parent".into(), "child".into()),
                ("reactivate".into(), "parent".into(), "child".into())
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn root_input_delivery_is_attributed_and_scoped_while_event_pages_advance() {
        let store = Arc::new(InMemoryEventStore::new());
        seed_session(&store, "owned-root", None, Some("channel-a")).await;
        seed_session(&store, "foreign-root", None, Some("channel-b")).await;
        seed_session(&store, "owned-child", Some("owned-root"), Some("channel-a")).await;
        let owned_id = astrcode_core::types::SessionId::new("owned-root");
        for payload in [
            DurableEventPayload::TurnStarted,
            DurableEventPayload::TurnEnded {
                reason: astrcode_core::event::TurnEndReason::Completed {
                    finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                },
            },
            DurableEventPayload::ModelIdChanged {
                model_id: "next-model".into(),
            },
        ] {
            store
                .append_event(DurableEvent::session(owned_id.clone(), payload))
                .await
                .expect("append event");
        }

        let ops = Arc::new(CapturingSessionOps::default());
        let event_reader: Arc<dyn EventReader> = store.clone();
        let session_reader: Arc<dyn SessionReader> = store;
        let router = HostRouter::from_backends(HostBackends {
            event_reader: Some(event_reader),
            session_reader: Some(session_reader),
            ..Default::default()
        });
        let root_ctx = InvokeContext {
            extension_id: "channel-a".into(),
            working_dir: Some("/workspace".into()),
            session_ops: Some(ops.clone()),
            declared_capabilities: vec![ExtensionCapability::InputDelivery],
            ..Default::default()
        };

        let spoof = router
            .invoke(
                "astrcode.session.root.create",
                json!({ "source_extension": "channel-b" }),
                &root_ctx,
            )
            .await
            .expect_err("source attribution is host-owned");
        assert_eq!(spoof.code_enum(), Some(WireErrorCode::InvalidInput));
        let created = router
            .invoke("astrcode.session.root.create", json!({}), &root_ctx)
            .await
            .expect("create attributed root");
        assert_eq!(created["session_id"], "root");
        {
            let root_creates = ops.root_creates.lock().expect("root creates lock");
            assert_eq!(root_creates.len(), 1);
            assert_eq!(
                root_creates[0].source_extension.as_deref(),
                Some("channel-a")
            );
        }

        let state = router
            .invoke(
                "astrcode.session.root.state",
                json!({ "target_session_id": "owned-root" }),
                &root_ctx,
            )
            .await
            .expect("read owned root state without caller session");
        assert_eq!(state["message_count"], 2);
        for target in ["foreign-root", "owned-child"] {
            let error = router
                .invoke(
                    "astrcode.session.root.state",
                    json!({ "target_session_id": target }),
                    &root_ctx,
                )
                .await
                .expect_err("foreign or child session must be rejected");
            assert_eq!(error.code_enum(), Some(WireErrorCode::PermissionDenied));
        }

        router
            .invoke(
                "astrcode.session.root.submit_turn",
                json!({
                    "target_session_id": "owned-root",
                    "user_prompt": "hello",
                    "wait_for_result": false
                }),
                &root_ctx,
            )
            .await
            .expect("submit to owned root");
        {
            let submits = ops.submits.lock().expect("submits lock");
            assert_eq!(submits.len(), 1);
            assert_eq!(submits[0].access.caller_session_id, "owned-root");
            assert_eq!(submits[0].access.target_session_id, "owned-root");
        }
        let denied = router
            .invoke(
                "astrcode.session.root.submit_turn",
                json!({
                    "target_session_id": "foreign-root",
                    "user_prompt": "hello",
                    "wait_for_result": false
                }),
                &root_ctx,
            )
            .await
            .expect_err("foreign root submit must be rejected");
        assert_eq!(denied.code_enum(), Some(WireErrorCode::PermissionDenied));
        assert_eq!(ops.submits.lock().expect("submits lock").len(), 1);

        let missing_grant = router
            .invoke(
                "astrcode.session.root.create",
                json!({}),
                &InvokeContext {
                    extension_id: "channel-a".into(),
                    session_ops: Some(ops),
                    ..Default::default()
                },
            )
            .await
            .expect_err("root creation needs input_delivery");
        assert_eq!(
            missing_grant.code_enum(),
            Some(WireErrorCode::PermissionDenied)
        );

        let missing_extension_identity = router
            .invoke(
                "astrcode.session.root.create",
                json!({}),
                &InvokeContext {
                    working_dir: Some("/workspace".into()),
                    session_ops: root_ctx.session_ops.clone(),
                    declared_capabilities: vec![ExtensionCapability::InputDelivery],
                    ..Default::default()
                },
            )
            .await
            .expect_err("root creation needs an attributed extension identity");
        assert_eq!(
            missing_extension_identity.code_enum(),
            Some(WireErrorCode::ContextUnavailable)
        );
        let missing_root_backend = router
            .invoke(
                "astrcode.session.root.create",
                json!({}),
                &InvokeContext {
                    extension_id: "channel-a".into(),
                    working_dir: Some("/workspace".into()),
                    declared_capabilities: vec![ExtensionCapability::InputDelivery],
                    ..Default::default()
                },
            )
            .await
            .expect_err("root creation needs session operations");
        assert_eq!(
            missing_root_backend.code_enum(),
            Some(WireErrorCode::BackendUnavailable)
        );

        let history_ctx = InvokeContext {
            extension_id: "history-test".into(),
            session_id: Some("owned-root".into()),
            declared_capabilities: vec![ExtensionCapability::SessionHistory],
            ..Default::default()
        };
        let first = router
            .invoke(
                "astrcode.session.read_events",
                json!({ "session_id": "owned-root", "limit": 2 }),
                &history_ctx,
            )
            .await
            .expect("first event page");
        assert_eq!(first["events"][0]["seq"], 0);
        assert_eq!(first["events"][1]["seq"], 1);
        assert_eq!(first["next_cursor"], "1");
        assert_eq!(first["has_more"], true);

        let next = router
            .invoke(
                "astrcode.session.read_events",
                json!({ "session_id": "owned-root", "cursor": "1", "limit": 2 }),
                &history_ctx,
            )
            .await
            .expect("next event page");
        assert_eq!(next["events"].as_array().expect("events").len(), 2);
        assert_eq!(next["events"][0]["seq"], 2);
        assert_eq!(next["events"][1]["seq"], 3);
        assert_eq!(next["next_cursor"], "3");
        assert_eq!(next["has_more"], false);

        let empty = router
            .invoke(
                "astrcode.session.read_events",
                json!({ "session_id": "owned-root", "cursor": "3", "limit": 2 }),
                &history_ctx,
            )
            .await
            .expect("empty terminal page");
        assert!(empty["events"].as_array().expect("events").is_empty());
        assert_eq!(empty["next_cursor"], "3");
        assert_eq!(empty["has_more"], false);

        let invalid_limit = router
            .invoke(
                "astrcode.session.read_events",
                json!({ "session_id": "owned-root", "limit": 0 }),
                &history_ctx,
            )
            .await
            .expect_err("zero event limit must be rejected");
        assert_eq!(invalid_limit.code_enum(), Some(WireErrorCode::InvalidInput));
        let invalid_cursor = router
            .invoke(
                "astrcode.session.read_events",
                json!({ "session_id": "owned-root", "cursor": "not-a-sequence" }),
                &history_ctx,
            )
            .await
            .expect_err("non-numeric event cursor must be rejected");
        assert_eq!(
            invalid_cursor.code_enum(),
            Some(WireErrorCode::InvalidInput)
        );
        let missing_context = router
            .invoke(
                "astrcode.session.read_events",
                json!({ "session_id": "owned-root" }),
                &InvokeContext {
                    declared_capabilities: vec![ExtensionCapability::SessionHistory],
                    ..Default::default()
                },
            )
            .await
            .expect_err("event history needs caller session context");
        assert_eq!(
            missing_context.code_enum(),
            Some(WireErrorCode::ContextUnavailable)
        );
        let missing_backend = HostRouter::from_backends(HostBackends::default())
            .invoke(
                "astrcode.session.read_events",
                json!({ "session_id": "owned-root" }),
                &history_ctx,
            )
            .await
            .expect_err("event history needs event reader");
        assert_eq!(
            missing_backend.code_enum(),
            Some(WireErrorCode::BackendUnavailable)
        );
    }

    #[tokio::test]
    async fn root_create_resolves_working_dir_from_request_or_context() {
        let workspace = tempfile::tempdir().expect("workspace");
        let explicit = tempfile::tempdir().expect("explicit working_dir");
        let ops = Arc::new(CapturingSessionOps::default());
        let router = HostRouter::from_backends(HostBackends::default());
        let detached_ctx = || InvokeContext {
            extension_id: "channel-a".into(),
            session_ops: Some(ops.clone()),
            declared_capabilities: vec![ExtensionCapability::InputDelivery],
            ..Default::default()
        };

        // 显式 working_dir:detached 上下文(无 ctx.working_dir)也可创建。
        let created = router
            .invoke(
                "astrcode.session.root.create",
                json!({ "working_dir": explicit.path().to_string_lossy() }),
                &detached_ctx(),
            )
            .await
            .expect("explicit working_dir creates root without workspace context");
        assert_eq!(created["session_id"], "root");
        {
            let root_creates = ops.root_creates.lock().expect("root creates lock");
            assert_eq!(
                root_creates[0].working_dir,
                std::fs::canonicalize(explicit.path())
                    .expect("canonicalize explicit working_dir")
                    .to_string_lossy()
            );
        }

        // 省略 working_dir:回退 ctx.working_dir(handler 内调用的既有行为)。
        let created = router
            .invoke(
                "astrcode.session.root.create",
                json!({}),
                &InvokeContext {
                    working_dir: Some(workspace.path().to_string_lossy().into_owned()),
                    ..detached_ctx()
                },
            )
            .await
            .expect("legacy empty request falls back to the call context");
        assert_eq!(created["session_id"], "root");
        {
            let root_creates = ops.root_creates.lock().expect("root creates lock");
            assert_eq!(
                root_creates[1].working_dir,
                workspace.path().to_string_lossy()
            );
        }

        // 请求与上下文都缺 working_dir:context_unavailable。
        let missing = router
            .invoke("astrcode.session.root.create", json!({}), &detached_ctx())
            .await
            .expect_err("create without any working_dir must fail");
        assert_eq!(missing.code_enum(), Some(WireErrorCode::ContextUnavailable));

        // 显式 working_dir 必须是已存在的目录。
        let invalid = router
            .invoke(
                "astrcode.session.root.create",
                json!({ "working_dir": explicit.path().join("missing").to_string_lossy() }),
                &detached_ctx(),
            )
            .await
            .expect_err("nonexistent working_dir must be rejected");
        assert_eq!(invalid.code_enum(), Some(WireErrorCode::InvalidInput));
    }

    #[tokio::test]
    async fn root_create_forwards_customization_fields() {
        let ops = Arc::new(CapturingSessionOps::default());
        let router = HostRouter::from_backends(HostBackends::default());
        let ctx = InvokeContext {
            extension_id: "channel-a".into(),
            working_dir: Some("/workspace".into()),
            session_ops: Some(ops.clone()),
            declared_capabilities: vec![ExtensionCapability::InputDelivery],
            ..Default::default()
        };

        let created = router
            .invoke(
                "astrcode.session.root.create",
                json!({
                    "system_prompt": "nightly reviewer mode",
                    "model_preference": "mock",
                    "tool_selection": { "mode": "only", "names": ["read", "grep"] }
                }),
                &ctx,
            )
            .await
            .expect("create customized root");
        assert_eq!(created["session_id"], "root");
        {
            let root_creates = ops.root_creates.lock().expect("root creates lock");
            assert_eq!(root_creates.len(), 1);
            assert_eq!(
                root_creates[0].system_prompt.as_deref(),
                Some("nightly reviewer mode")
            );
            assert_eq!(root_creates[0].model_preference.as_deref(), Some("mock"));
            assert_eq!(
                root_creates[0].tool_selection,
                Some(SessionToolSelection::Only {
                    names: vec!["grep".into(), "read".into()]
                })
            );
        }

        // 空工具名在边界被拒,校验语义与 configure_tools 一致。
        let invalid = router
            .invoke(
                "astrcode.session.root.create",
                json!({ "tool_selection": { "mode": "only", "names": ["read", " "] } }),
                &ctx,
            )
            .await
            .expect_err("blank tool names must be rejected");
        assert_eq!(invalid.code_enum(), Some(WireErrorCode::InvalidInput));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn root_fork_authorizes_owned_or_context_session_sources() {
        let store = Arc::new(InMemoryEventStore::new());
        seed_session(&store, "owned-root", None, Some("channel-a")).await;
        seed_session(&store, "foreign-root", None, Some("channel-b")).await;
        seed_session(
            &store,
            "context-child",
            Some("owned-root"),
            Some("other-ext"),
        )
        .await;
        let ops = Arc::new(CapturingSessionOps::default());
        let session_reader: Arc<dyn SessionReader> = store;
        let router = HostRouter::from_backends(HostBackends {
            session_reader: Some(session_reader),
            ..Default::default()
        });
        // 后台上下文:无 session 归属,只能分叉自己拥有的顶层会话。
        let background_ctx = InvokeContext {
            extension_id: "channel-a".into(),
            session_ops: Some(ops.clone()),
            declared_capabilities: vec![ExtensionCapability::InputDelivery],
            ..Default::default()
        };

        let forked = router
            .invoke(
                "astrcode.session.root.fork",
                json!({ "source_session_id": "owned-root", "at_cursor": "7" }),
                &background_ctx,
            )
            .await
            .expect("fork an owned top-level session");
        assert_eq!(forked["session_id"], "forked-root");
        {
            let forks = ops.forks.lock().expect("forks lock");
            assert_eq!(forks.len(), 1);
            assert_eq!(forks[0].source_session_id, "owned-root");
            assert_eq!(forks[0].at_cursor.as_deref(), Some("7"));
            // 归属由宿主从调用上下文注入,payload 无法伪造。
            assert_eq!(forks[0].source_extension.as_deref(), Some("channel-a"));
        }

        for source in ["foreign-root", "context-child"] {
            let error = router
                .invoke(
                    "astrcode.session.root.fork",
                    json!({ "source_session_id": source }),
                    &background_ctx,
                )
                .await
                .expect_err("background fork must be limited to owned top-level sessions");
            assert_eq!(error.code_enum(), Some(WireErrorCode::PermissionDenied));
        }
        assert_eq!(ops.forks.lock().expect("forks lock").len(), 1);

        // handler 内调用:分叉当前上下文会话(即使是别人的子会话)是唯一放宽。
        let context_ctx = InvokeContext {
            extension_id: "channel-a".into(),
            session_id: Some("context-child".into()),
            session_ops: Some(ops.clone()),
            declared_capabilities: vec![ExtensionCapability::InputDelivery],
            ..Default::default()
        };
        router
            .invoke(
                "astrcode.session.root.fork",
                json!({ "source_session_id": "context-child" }),
                &context_ctx,
            )
            .await
            .expect("fork the invocation-context session");
        {
            let forks = ops.forks.lock().expect("forks lock");
            assert_eq!(forks.len(), 2);
            assert_eq!(forks[1].source_session_id, "context-child");
            assert_eq!(forks[1].at_cursor, None);
        }

        // 归属字段不可从 payload 伪造(deny_unknown_fields)。
        let spoof = router
            .invoke(
                "astrcode.session.root.fork",
                json!({ "source_session_id": "owned-root", "source_extension": "channel-b" }),
                &background_ctx,
            )
            .await
            .expect_err("source attribution is host-owned");
        assert_eq!(spoof.code_enum(), Some(WireErrorCode::InvalidInput));

        // 与其余 root 操作同一能力门。
        let unauthorized = router
            .invoke(
                "astrcode.session.root.fork",
                json!({ "source_session_id": "owned-root" }),
                &InvokeContext {
                    extension_id: "channel-a".into(),
                    session_ops: Some(ops),
                    ..Default::default()
                },
            )
            .await
            .expect_err("fork requires input_delivery");
        assert_eq!(
            unauthorized.code_enum(),
            Some(WireErrorCode::PermissionDenied)
        );
    }

    #[tokio::test]
    async fn dispose_root_recycles_only_owned_top_level_sessions() {
        let store = Arc::new(InMemoryEventStore::new());
        seed_session(&store, "owned-root", None, Some("channel-a")).await;
        seed_session(&store, "foreign-root", None, Some("channel-b")).await;
        seed_session(&store, "owned-child", Some("owned-root"), Some("channel-a")).await;
        let session_reader: Arc<dyn SessionReader> = store;
        let router = HostRouter::from_backends(HostBackends {
            session_reader: Some(session_reader),
            ..Default::default()
        });
        let ops = Arc::new(CapturingSessionOps::default());
        let ctx = InvokeContext {
            extension_id: "channel-a".into(),
            session_ops: Some(ops.clone()),
            declared_capabilities: vec![ExtensionCapability::InputDelivery],
            ..Default::default()
        };

        let disposed = router
            .invoke(
                "astrcode.session.root.dispose",
                json!({ "target_session_id": "owned-root" }),
                &ctx,
            )
            .await
            .expect("dispose owned root");
        assert_eq!(disposed, json!({ "ok": true }));
        {
            let calls = ops.lifecycle_calls.lock().expect("lifecycle calls");
            assert_eq!(
                calls.as_slice(),
                &[("recycle".into(), "owned-root".into(), "owned-root".into())]
            );
        }

        for target in ["foreign-root", "owned-child"] {
            let error = router
                .invoke(
                    "astrcode.session.root.dispose",
                    json!({ "target_session_id": target }),
                    &ctx,
                )
                .await
                .expect_err("foreign or child session must be rejected");
            assert_eq!(error.code_enum(), Some(WireErrorCode::PermissionDenied));
        }
        assert_eq!(
            ops.lifecycle_calls.lock().expect("lifecycle calls").len(),
            1
        );
    }

    #[tokio::test]
    async fn invoke_stream_rejects_precancelled_token() {
        let router = HostRouter::from_backends(HostBackends::default());
        let token = CancellationToken::new();
        token.cancel();
        let ctx = InvokeContext {
            cancel_token: Some(token),
            declared_capabilities: vec![ExtensionCapability::Model],
            ..Default::default()
        };
        let Err(err) = router
            .invoke_event_stream("astrcode.llm.chat", json!({ "messages": [] }), &ctx)
            .await
        else {
            panic!("pre-cancelled stream unexpectedly opened");
        };
        assert_eq!(err.code_enum(), Some(WireErrorCode::Cancelled));
    }

    #[tokio::test]
    async fn llm_capability_preserves_typed_requests_and_collected_stream_contract() {
        let provider = Arc::new(CapturingLlm::default());
        let router = HostRouter::from_backends(HostBackends {
            default_llm: Some(provider.clone()),
            ..Default::default()
        });
        let messages = vec![
            LlmMessage {
                role: astrcode_core::llm::LlmRole::User,
                content: vec![
                    LlmContent::Text {
                        text: "describe".into(),
                    },
                    LlmContent::image_base64("AAE=", "image/png", Some("input.png".into())),
                ],
                name: None,
                reasoning_content: None,
            },
            LlmMessage {
                role: astrcode_core::llm::LlmRole::Assistant,
                content: vec![LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "call-1".into(),
                    name: "lookup".into(),
                    arguments: json!({ "query": "typed" }),
                    raw_arguments: None,
                }],
                name: None,
                reasoning_content: Some("must inspect".into()),
            },
            LlmMessage::tool("lookup", "call-1", "done", false),
        ];
        let default_request = astrcode_extension_sdk::host::llm_chat_request(messages.clone());
        assert_eq!(default_request.max_output_tokens, None);
        let default_input =
            serde_json::to_value(default_request).expect("serialize default model request");
        assert!(default_input.get("maxOutputTokens").is_none());
        let capped_input = serde_json::to_value(
            astrcode_extension_sdk::host::llm_chat_request(messages.clone())
                .with_max_output_tokens(321),
        )
        .expect("serialize capped model request");
        assert_eq!(capped_input["maxOutputTokens"], 321);
        let ctx = InvokeContext {
            declared_capabilities: vec![ExtensionCapability::Model],
            model_id: Some("session-model".into()),
            ..Default::default()
        };

        let output = router
            .invoke("astrcode.llm.chat", capped_input, &ctx)
            .await
            .expect("invoke typed model");
        let output = serde_json::from_value::<HostLlmChatOutput>(output)
            .expect("deserialize typed model output");
        assert_eq!(output.content, "hello world");
        assert_eq!(output.model, "session-model");

        let mut events = router
            .invoke_event_stream("astrcode.llm.chat", default_input, &ctx)
            .await
            .expect("open typed model stream");
        let mut deltas = Vec::new();
        let mut completed = None;
        while let Some(event) = events.next().await {
            match event {
                astrcode_extension_sdk::wire::protocol::ModelStreamEvent::ContentDelta {
                    content,
                } => deltas.push(content),
                astrcode_extension_sdk::wire::protocol::ModelStreamEvent::Completed { output } => {
                    completed = Some(output);
                },
                _ => {},
            }
        }
        assert_eq!(deltas, ["hello ", "world"]);
        let completed = completed.expect("completed stream event");
        assert_eq!(completed["content"], "hello world");
        assert_eq!(completed["model"], "session-model");

        {
            let captured = provider.requests.lock().expect("model requests");
            assert_eq!(captured.len(), 2);
            for idx in [0, 1] {
                assert_eq!(
                    captured[idx]
                        .messages
                        .iter()
                        .map(|m| m.as_ref())
                        .collect::<Vec<_>>(),
                    messages.iter().collect::<Vec<_>>()
                );
                assert!(captured[idx].tools.is_empty());
            }
            assert_eq!(captured[0].max_output_tokens, Some(321));
            assert_eq!(captured[1].max_output_tokens, None);
        }

        let zero_limit = router
            .invoke(
                "astrcode.llm.chat",
                json!({
                    "messages": [{
                        "role": "user",
                        "content": [{ "type": "text", "text": "hello" }]
                    }],
                    "maxOutputTokens": 0
                }),
                &ctx,
            )
            .await
            .expect_err("zero output limit must be rejected at the host boundary");
        assert_eq!(zero_limit.code_enum(), Some(WireErrorCode::InvalidInput));

        let legacy = router
            .invoke(
                "astrcode.llm.chat",
                json!({ "messages": [{ "role": "user", "content": "legacy" }] }),
                &ctx,
            )
            .await
            .expect_err("legacy string-only messages must not be silently coerced");
        assert_eq!(legacy.code_enum(), Some(WireErrorCode::InvalidInput));
    }

    #[tokio::test]
    async fn caller_control_drops_stalled_session_and_llm_futures() {
        let session_dropped = Arc::new(AtomicBool::new(false));
        let session_ops = Arc::new(CapturingSessionOps {
            stalled_state: Some(Arc::clone(&session_dropped)),
            ..Default::default()
        });
        let session_router = HostRouter::from_backends(HostBackends::default());
        let session_ctx = InvokeContext {
            session_id: Some("parent".into()),
            session_ops: Some(session_ops),
            declared_capabilities: vec![ExtensionCapability::SessionControl],
            ..Default::default()
        };
        let session_input = json!({ "target_session_id": "child" });

        let timed = tokio::time::timeout(
            Duration::from_millis(20),
            session_router.invoke(
                "astrcode.session.control.state",
                session_input,
                &session_ctx,
            ),
        )
        .await;

        assert!(
            timed.is_err(),
            "the session operation should remain stalled"
        );
        assert!(
            session_dropped.load(Ordering::SeqCst),
            "the caller timeout must drop the SessionOperations future"
        );

        let llm_started = Arc::new(Notify::new());
        let llm_dropped = Arc::new(AtomicBool::new(false));
        let llm_router = HostRouter::from_backends(HostBackends {
            default_llm: Some(Arc::new(CapturingLlm {
                stalled: Some((Arc::clone(&llm_started), Arc::clone(&llm_dropped))),
                ..Default::default()
            })),
            ..Default::default()
        });
        let cancellation = CancellationToken::new();
        let llm_ctx = InvokeContext {
            cancel_token: Some(cancellation.clone()),
            declared_capabilities: vec![ExtensionCapability::Model],
            ..Default::default()
        };
        let llm_input = serde_json::to_value(astrcode_extension_sdk::host::llm_chat_request(vec![
            LlmMessage::user("hello"),
        ]))
        .expect("serialize LLM request");
        let invoke = llm_router.invoke("astrcode.llm.chat", llm_input, &llm_ctx);
        tokio::pin!(invoke);
        tokio::select! {
            () = llm_started.notified() => {},
            output = &mut invoke => panic!("stalled LLM returned early: {output:?}"),
        }
        cancellation.cancel();

        let error = invoke
            .await
            .expect_err("cancellation should end the invoke");
        assert_eq!(error.code_enum(), Some(WireErrorCode::Cancelled));
        assert!(
            llm_dropped.load(Ordering::SeqCst),
            "cancelling the caller must drop LlmProvider::generate_request"
        );
    }

    #[derive(Default)]
    struct FakeOutboundNetwork {
        calls: AtomicUsize,
        request: Mutex<Option<astrcode_extension_sdk::host::internal::OutboundNetworkRequest>>,
    }

    #[derive(Default)]
    struct CapturingLlm {
        requests: Mutex<Vec<LlmRequest>>,
        stalled: Option<(Arc<Notify>, Arc<AtomicBool>)>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for CapturingLlm {
        async fn generate_request(
            &self,
            request: LlmRequest,
        ) -> Result<tokio::sync::mpsc::UnboundedReceiver<LlmEvent>, astrcode_core::llm::LlmError>
        {
            if let Some((started, dropped)) = &self.stalled {
                let _probe = DropProbe(Arc::clone(dropped));
                started.notify_one();
                std::future::pending::<()>().await;
            }
            self.requests
                .lock()
                .expect("captured requests")
                .push(request);
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            tx.send(LlmEvent::ContentDelta {
                delta: "hello ".into(),
            })
            .expect("send first delta");
            tx.send(LlmEvent::ContentDelta {
                delta: "world".into(),
            })
            .expect("send second delta");
            tx.send(LlmEvent::Done {
                finish_reason: "stop".into(),
            })
            .expect("send completion");
            Ok(rx)
        }

        fn model_limits(&self) -> ModelLimits {
            ModelLimits {
                max_input_tokens: 8_192,
                max_output_tokens: 1_024,
            }
        }
    }

    #[async_trait::async_trait]
    impl OutboundNetworkService for FakeOutboundNetwork {
        async fn request(
            &self,
            request: astrcode_extension_sdk::host::internal::OutboundNetworkRequest,
            _cancellation: Option<CancellationToken>,
        ) -> Result<
            astrcode_extension_sdk::host::internal::OutboundNetworkResponse,
            astrcode_extension_sdk::host::internal::OutboundNetworkError,
        > {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(request.url, "https://example.com/start");
            *self.request.lock().expect("network request") = Some(request);
            Ok(
                astrcode_extension_sdk::host::internal::OutboundNetworkResponse {
                    final_url: "https://example.com/final".into(),
                    status: 200,
                    headers: BTreeMap::new(),
                    body: vec![255, 0, 1],
                },
            )
        }
    }

    #[derive(Default)]
    struct CapturingSessionOps {
        root_creates: Mutex<Vec<CreateRootSessionRequest>>,
        creates: Mutex<Vec<CreateSessionRequest>>,
        forks: Mutex<Vec<ForkSessionRequest>>,
        submits: Mutex<Vec<SubmitTurnRequest>>,
        tool_configurations: Mutex<Vec<(String, String, SessionToolSelection)>>,
        lifecycle_calls: Mutex<Vec<(String, String, String)>>,
        stalled_state: Option<Arc<AtomicBool>>,
    }

    async fn seed_session(
        store: &InMemoryEventStore,
        session_id: &str,
        parent_session_id: Option<&str>,
        source_extension: Option<&str>,
    ) {
        let session_id = astrcode_core::types::SessionId::new(session_id);
        store
            .create_session(DurableEvent::session(
                session_id,
                DurableEventPayload::SessionStarted(SessionStarted {
                    working_dir: "/workspace".into(),
                    model_id: "test-model".into(),
                    model_override: None,
                    parent: parent_session_id.map(|parent| ParentSessionRef {
                        session_id: astrcode_core::types::SessionId::new(parent),
                    }),
                    tool_selection: SessionToolSelection::default(),
                    source_extension: source_extension.map(str::to_owned),
                    initial_system_prompt: PersistedSystemPrompt {
                        text: "system".into(),
                        fingerprint: "fingerprint".into(),
                        extra_system_prompt: None,
                        source: SystemPromptSource::Native,
                    },
                }),
            ))
            .await
            .expect("seed session");
    }

    #[async_trait::async_trait]
    impl SessionOperations for CapturingSessionOps {
        async fn create_root_session(
            &self,
            request: CreateRootSessionRequest,
        ) -> Result<SessionHandle, SessionApiError> {
            self.root_creates
                .lock()
                .expect("root creates lock")
                .push(request);
            Ok(SessionHandle {
                session_id: "root".into(),
            })
        }

        async fn create_session(
            &self,
            _parent_session_id: &str,
            request: CreateSessionRequest,
        ) -> Result<SessionHandle, SessionApiError> {
            let mut creates = self.creates.lock().expect("creates lock");
            creates.push(request);
            Ok(SessionHandle {
                session_id: format!("child-{}", creates.len()),
            })
        }

        async fn fork_session(
            &self,
            request: ForkSessionRequest,
        ) -> Result<SessionHandle, SessionApiError> {
            self.forks.lock().expect("forks lock").push(request);
            Ok(SessionHandle {
                session_id: "forked-root".into(),
            })
        }

        async fn inject_message(
            &self,
            _access: SessionAccess<'_>,
            _content: String,
        ) -> Result<SessionDeliveryOutcome, SessionApiError> {
            Ok(SessionDeliveryOutcome::Injected {
                turn_id: "turn-injected".into(),
            })
        }

        async fn queue_or_start(
            &self,
            _access: SessionAccess<'_>,
            _content: String,
        ) -> Result<SessionDeliveryOutcome, SessionApiError> {
            Ok(SessionDeliveryOutcome::Queued { queue_len: 1 })
        }

        async fn defer_context(
            &self,
            _access: SessionAccess<'_>,
            _content: String,
        ) -> Result<SessionDeliveryOutcome, SessionApiError> {
            Ok(SessionDeliveryOutcome::Injected {
                turn_id: "turn-deferred".into(),
            })
        }

        async fn configure_tools(
            &self,
            access: SessionAccess<'_>,
            selection: SessionToolSelection,
        ) -> Result<SessionToolSelection, SessionApiError> {
            self.tool_configurations
                .lock()
                .expect("tool configurations")
                .push((
                    access.caller_session_id.into(),
                    access.target_session_id.into(),
                    selection.clone(),
                ));
            Ok(selection)
        }

        async fn submit_turn(
            &self,
            request: SubmitTurnRequest,
        ) -> Result<SubmitTurnResult, SessionApiError> {
            let wait_for_result = request.wait_for_result;
            // 触发器:user_prompt 为 "fail" 时模拟 turn 失败(对应 server 侧
            // TurnScheduleError::Turn 经 SessionApiError::internal 保留的错误消息)。
            let failed = request.user_prompt == "fail";
            self.submits.lock().expect("submits lock").push(request);
            if failed {
                return Err(SessionApiError::internal_msg(
                    "turn failed: provider exploded: quota exhausted",
                ));
            }
            if wait_for_result {
                return Ok(SubmitTurnResult::Completed {
                    content: "done".into(),
                });
            }
            Ok(SubmitTurnResult::Backgrounded {
                task_id: "task".into(),
                session_id: "child".into(),
            })
        }

        async fn query_session(
            &self,
            _access: SessionAccess<'_>,
        ) -> Result<SessionStatus, SessionApiError> {
            Ok(SessionStatus {
                alive: true,
                has_active_turn: false,
                last_finish_reason: None,
                message_count: 0,
            })
        }

        async fn session_state(
            &self,
            access: SessionAccess<'_>,
        ) -> Result<SessionState, SessionApiError> {
            if let Some(dropped) = &self.stalled_state {
                let _probe = DropProbe(Arc::clone(dropped));
                std::future::pending::<()>().await;
            }
            self.lifecycle_calls.lock().expect("lifecycle calls").push((
                "state".into(),
                access.caller_session_id.into(),
                access.target_session_id.into(),
            ));
            Ok(SessionState {
                lifecycle: SessionLifecycleState::Recycled,
                phase: astrcode_core::event::Phase::Idle,
                active_turn_id: None,
                queued_inputs: 0,
                message_count: 2,
            })
        }

        async fn recycle_session(&self, access: SessionAccess<'_>) -> Result<(), SessionApiError> {
            self.lifecycle_calls.lock().expect("lifecycle calls").push((
                "recycle".into(),
                access.caller_session_id.into(),
                access.target_session_id.into(),
            ));
            Ok(())
        }

        async fn cancel_turn(&self, _access: SessionAccess<'_>) -> Result<bool, SessionApiError> {
            Ok(true)
        }

        async fn delete_session(&self, _access: SessionAccess<'_>) -> Result<(), SessionApiError> {
            Ok(())
        }

        async fn restore_session(&self, _access: SessionAccess<'_>) -> Result<(), SessionApiError> {
            Ok(())
        }

        async fn reactivate_session(
            &self,
            access: SessionAccess<'_>,
        ) -> Result<SessionReactivation, SessionApiError> {
            self.lifecycle_calls.lock().expect("lifecycle calls").push((
                "reactivate".into(),
                access.caller_session_id.into(),
                access.target_session_id.into(),
            ));
            Ok(SessionReactivation { reactivated: true })
        }
    }

    #[tokio::test]
    async fn typed_dispatch_enforces_wire_request_validators() {
        use astrcode_extension_sdk::host::{
            HOST_SESSION_STATE_VALUE_MAX_BYTES, HOST_WORKSPACE_MAX_FILE_BYTES,
            HOST_WORKSPACE_MAX_LINE_LIMIT, HOST_WORKSPACE_MAX_PATCH_BYTES,
            HostSessionStateReadRequest, HostSessionStateWriteRequest,
            HostWorkspaceApplyPatchRequest, HostWorkspaceReadRequest,
        };

        let temp = tempfile::tempdir().expect("tempdir");
        let router = HostRouter::from_backends(HostBackends::default());
        let ctx = InvokeContext {
            extension_id: "typed-guard-test".into(),
            session_id: Some("session-1".into()),
            working_dir: Some(temp.path().to_string_lossy().into_owned()),
            session_store_dir: Some(temp.path().to_path_buf()),
            tasks: Some(extension_tasks("typed-guard-test")),
            declared_capabilities: vec![
                ExtensionCapability::WorkspaceRead,
                ExtensionCapability::WorkspaceWrite,
            ],
            ..Default::default()
        };

        let cases: Vec<(HostOperation, Box<dyn Any + Send>)> = vec![
            (
                HostOperation::SessionStateRead,
                Box::new(HostSessionStateReadRequest {
                    key: "../escape".into(),
                }),
            ),
            (
                HostOperation::SessionStateWrite,
                Box::new(HostSessionStateWriteRequest {
                    key: "valid_key".into(),
                    content: "x".repeat(HOST_SESSION_STATE_VALUE_MAX_BYTES + 1),
                }),
            ),
            (
                HostOperation::WorkspaceApplyPatch,
                Box::new(HostWorkspaceApplyPatchRequest {
                    patch: "p".repeat(HOST_WORKSPACE_MAX_PATCH_BYTES + 1),
                }),
            ),
            (
                HostOperation::WorkspaceRead,
                Box::new(HostWorkspaceReadRequest {
                    path: "demo.txt".into(),
                    max_bytes: Some(HOST_WORKSPACE_MAX_FILE_BYTES as u64 + 1),
                    line_offset: 0,
                    line_limit: None,
                }),
            ),
            (
                HostOperation::WorkspaceRead,
                Box::new(HostWorkspaceReadRequest {
                    path: "demo.txt".into(),
                    max_bytes: None,
                    line_offset: 0,
                    line_limit: Some(HOST_WORKSPACE_MAX_LINE_LIMIT + 1),
                }),
            ),
        ];

        for (operation, payload) in cases {
            let err = router
                .invoke_operation_typed(operation, payload, &ctx)
                .await
                .expect_err("invalid typed request must be rejected");
            assert_eq!(
                err.code,
                WireErrorCode::InvalidInput.as_str(),
                "operation {} returned unexpected error: {err:?}",
                operation.wire_name()
            );
        }
    }

    #[tokio::test]
    async fn storage_operations_enforce_storage_resource_lease() {
        use astrcode_core::tool::access::{HostResource, ResourceLease, ToolPlan};
        use astrcode_extension_sdk::host::{
            HostStorageDeleteRequest, HostStorageGetRequest, HostStorageListRequest,
            HostStorageSetRequest,
        };

        let store_dir = tempfile::tempdir().expect("tempdir");
        let router = HostRouter::from_backends(HostBackends {
            global_store_dir: Some(store_dir.path().to_path_buf()),
            ..Default::default()
        });
        let denied_ctx = InvokeContext {
            extension_id: "storage-lease-ext".into(),
            declared_capabilities: vec![],
            resource_lease: Some(ResourceLease::from_plan(&ToolPlan::host(
                HostResource::Session,
            ))),
            tasks: Some(
                astrcode_extension_sdk::extension::internal::extension_tasks("storage-lease-test"),
            ),
            ..Default::default()
        };

        let denied_cases: Vec<(HostOperation, serde_json::Value)> = vec![
            (
                HostOperation::StorageSet,
                serde_json::to_value(HostStorageSetRequest {
                    key: "k".into(),
                    value: json!({"v": 1}),
                })
                .unwrap(),
            ),
            (
                HostOperation::StorageGet,
                serde_json::to_value(HostStorageGetRequest { key: "k".into() }).unwrap(),
            ),
            (
                HostOperation::StorageList,
                serde_json::to_value(HostStorageListRequest { prefix: None }).unwrap(),
            ),
            (
                HostOperation::StorageDelete,
                serde_json::to_value(HostStorageDeleteRequest { key: "k".into() }).unwrap(),
            ),
        ];

        for (operation, payload) in denied_cases {
            let error = router
                .invoke_operation(operation, payload, &denied_ctx)
                .await
                .expect_err("storage op without HostResource::Storage lease must fail");
            assert_eq!(
                error.code_enum(),
                Some(WireErrorCode::PermissionDenied),
                "unexpected error for {}: {error:?}",
                operation.wire_name()
            );
        }

        let allowed_ctx = InvokeContext {
            resource_lease: Some(ResourceLease::from_plan(&ToolPlan::host(
                HostResource::Storage,
            ))),
            ..denied_ctx
        };
        router
            .invoke_operation_typed(
                HostOperation::StorageSet,
                Box::new(HostStorageSetRequest {
                    key: "k".into(),
                    value: json!({"ok": true}),
                }),
                &allowed_ctx,
            )
            .await
            .expect("storage set with HostResource::Storage lease must succeed");
        let got = router
            .invoke_operation(
                HostOperation::StorageGet,
                serde_json::to_value(HostStorageGetRequest { key: "k".into() }).unwrap(),
                &allowed_ctx,
            )
            .await
            .expect("storage get with HostResource::Storage lease must succeed");
        assert_eq!(got["value"]["ok"], true);
    }
}
