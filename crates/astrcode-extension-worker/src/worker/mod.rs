//! Worker 运行时：扩展子进程入口。

mod builder;
mod host;
mod registry;

use std::{collections::BTreeSet, future::Future, io, pin::Pin, sync::Arc};

pub use astrcode_s5r_runtime::InvocationCancellation as CancelToken;
use astrcode_s5r_runtime::wire::{HandlerEffect, HandlerResult, ProcessStdioTransport};
pub use builder::{
    command_handler, config_update_handler, config_view_handler, continue_after_stop_handler,
    custom_event_handler, custom_event_handler_args, hook_handler, hook_handler_args, http_handler,
    parse_hook_input, parse_tool_arguments, post_compact_handler, post_tool_use_handler,
    pre_compact_handler, pre_tool_use_handler, prompt_build_handler, provider_contribution_handler,
    provider_handler, service_handler, tool_handler, tool_handler_args,
    tool_input_transform_handler, tool_planner, tool_planner_args,
};
pub use host::{
    BackgroundHost, BackgroundRootSessionClient, BackgroundStorageClient, EventClient,
    ExtensionHttpClient, HostAvailableModel, HostClient, HostConfigureSessionModelOutput,
    HostConfigureSessionModelRequest, HostConfigureSessionToolsOutput,
    HostConfigureSessionToolsRequest, HostCreateRootSessionRequest, HostCreateSessionOutput,
    HostCreateSessionRequest, HostEventEmitOutput, HostEventEmitRequest, HostListModelsOutput,
    HostLlmChatOutput, HostLlmChatRequest, HostLlmContent, HostLlmMessage, HostLlmRole,
    HostNetworkRedirectPolicy, HostNetworkRequest, HostNetworkResponse, HostOperation,
    HostProcessHandleOutput, HostProcessInputAction, HostProcessInputRequest,
    HostProcessListOutput, HostProcessOutput, HostProcessReadOutput, HostProcessReadRequest,
    HostProcessRequest, HostProcessStartRequest, HostProcessState, HostProcessStatusOutput,
    HostProcessTargetRequest, HostRecycleSessionRequest, HostRootSubmitTurnRequest,
    HostSessionCancelOutput, HostSessionDeliveryOutput, HostSessionEvent,
    HostSessionEventsPageOutput, HostSessionEventsPageRequest, HostSessionExecutionView,
    HostSessionInputRequest, HostSessionProviderMessagesOutput, HostSessionReactivateOutput,
    HostSessionStateOutput, HostSessionStateReadOutput, HostSessionStateReadRequest,
    HostSessionStateWriteRequest, HostSessionSummariesOutput, HostSessionSummary,
    HostSessionTargetRequest, HostSessionTokenUsage, HostSessionTokenUsageOutput,
    HostSessionTranscript, HostSessionTranscriptMessage, HostStorageDeleteOutput,
    HostStorageDeleteRequest, HostStorageGetOutput, HostStorageGetRequest, HostStorageListOutput,
    HostStorageListRequest, HostStorageSetRequest, HostSubmitTurnOutput, HostSubmitTurnRequest,
    HostToolResultReadOutput, HostToolResultReadRequest, HostWorkspaceApplyPatchOutput,
    HostWorkspaceApplyPatchRequest, HostWorkspaceEditOutput, HostWorkspaceEditRequest,
    HostWorkspaceGlobOutput, HostWorkspaceGlobRequest, HostWorkspaceGrepContextLine,
    HostWorkspaceGrepEntry, HostWorkspaceGrepMode, HostWorkspaceGrepOutput,
    HostWorkspaceGrepRequest, HostWorkspaceListEntry, HostWorkspaceListOutput,
    HostWorkspaceListRequest, HostWorkspaceReadOutput, HostWorkspaceReadRequest,
    HostWorkspaceTextChange, HostWorkspaceWriteOutput, HostWorkspaceWriteRequest, ModelClient,
    NetworkClient, ProcessClient, SessionControlClient, SessionHistoryClient, SessionInspectClient,
    SessionStateClient, StorageClient, ToolResultClient, WorkerHost, WorkspaceClient,
    llm_chat_request,
};
pub use registry::{
    CommandHandlerFn, ConfigUpdateHandlerFn, ConfigViewHandlerFn, CustomEventHandlerFn,
    HookHandlerFn, HttpHandlerFn, ServiceHandlerFn, ToolHandlerFn, ToolPlannerFn,
    WorkerCallContext, WorkerCommandContext, WorkerCommandInvocation, WorkerCustomEventContext,
    WorkerInvocationContext, WorkerServiceContext, WorkerToolPlanContext,
};
use serde_json::json;

use crate::WireErrorCode;

/// Explicit transport seam for worker integration tests. Not part of the author prelude.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    pub use super::host::{HostApi, invoke_host, with_host_api};
}

use crate::{
    builder::ExtensionToolDefinition,
    extension::{
        CompactEvent, ContinueAfterStopOptions, CustomEventSubscription, ExtensionCapability,
        HookMode, LifecycleEvent, TransportFeature,
    },
    worker::{
        host::{V3PeerHostApi, with_host_api},
        registry::HandlerRegistry,
    },
};

pub struct Worker {
    version: String,
    registry: HandlerRegistry,
    activation: Option<ActivationHandler>,
    shutdown: Option<ShutdownHandler>,
    background_host_tx: Option<tokio::sync::oneshot::Sender<host::BackgroundHost>>,
}

type ActivationHandler = Box<
    dyn FnOnce(serde_json::Value) -> Pin<Box<dyn Future<Output = Result<(), ErrorPayload>> + Send>>
        + Send,
>;

type ShutdownHandler =
    Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = Result<(), ErrorPayload>> + Send>> + Send>;

/// 一次 hook 注册的句柄：注册完成后可链式修饰可选属性。
///
/// 不调用任何修饰方法即为缺省行为（priority 0、匹配全部工具）。实现
/// `Deref/DerefMut<Target = Worker>`,现有的注册链式写法不受影响。
pub struct HookRegistration<'a> {
    worker: &'a mut Worker,
    hook_index: usize,
}

impl HookRegistration<'_> {
    /// 设置调度优先级（非负）：宿主按降序调度，同优先级保持注册顺序；0 即缺省。
    pub fn priority(self, priority: i32) -> Result<Self, ErrorPayload> {
        self.worker
            .registry
            .set_hook_priority(self.hook_index, priority)?;
        Ok(self)
    }

    /// 把 hook 限定到精确工具名集合；仅 tool_input_transform / pre_tool_use /
    /// post_tool_use 可声明，缺省匹配全部工具。
    pub fn tools(
        self,
        names: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<Self, ErrorPayload> {
        self.worker
            .registry
            .set_hook_tool_target(self.hook_index, names.into_iter().map(Into::into).collect())?;
        Ok(self)
    }
}

impl std::ops::Deref for HookRegistration<'_> {
    type Target = Worker;

    fn deref(&self) -> &Self::Target {
        self.worker
    }
}

impl std::ops::DerefMut for HookRegistration<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.worker
    }
}

impl Worker {
    pub fn service(
        &mut self,
        key: crate::extension::ServiceKey,
        handler: registry::ServiceHandlerFn,
    ) -> Result<&mut Self, ErrorPayload> {
        self.registry.register_service(key, handler)?;
        Ok(self)
    }
    pub fn dependency(
        &mut self,
        key: crate::extension::ServiceKey,
        kind: crate::extension::DependencyKind,
    ) -> Result<&mut Self, ErrorPayload> {
        self.registry.declare_service_dependency(key, kind)?;
        Ok(self)
    }
    pub fn allow_service(&mut self, key: crate::extension::ServiceKey) -> &mut Self {
        self.registry.allow_service(key);
        self
    }
    pub fn new(extension_id: impl Into<String>, version: impl Into<String>) -> Self {
        let extension_id = extension_id.into();
        Self {
            version: version.into(),
            registry: HandlerRegistry::new(extension_id),
            activation: None,
            shutdown: None,
            background_host_tx: None,
        }
    }

    /// Handles the complete host-owned configuration before this worker generation is published.
    pub fn on_activate<F, Fut>(&mut self, handler: F) -> &mut Self
    where
        F: FnOnce(serde_json::Value) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), ErrorPayload>> + Send + 'static,
    {
        self.activation = Some(Box::new(move |config| Box::pin(handler(config))));
        self
    }

    /// Registers a best-effort cleanup hook that runs once after the stdio driver ends.
    ///
    /// The hook runs only after a successful activation and for any driver outcome (clean
    /// EOF or error). The host does not wait for it and terminates the process tree after
    /// a bounded grace period, so keep it fast. `HostClient` is unavailable inside the
    /// hook: use it for worker-local cleanup (flushing files, closing worker-owned
    /// connections), not for reporting results back to the host.
    pub fn on_shutdown<F, Fut>(&mut self, handler: F) -> &mut Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), ErrorPayload>> + Send + 'static,
    {
        self.shutdown = Some(Box::new(move || Box::pin(handler())));
        self
    }

    /// 注册后台宿主句柄接收端;`run_stdio` 在 transport handshake 完成、driver 启动前交付。
    ///
    /// 交付的 [`BackgroundHost`] 不带 turn 作用域,可在 `tokio::spawn` 的后台任务中
    /// 长期使用(如轮询循环、驱动 root session 的外置 agent)。必须在 `run_stdio`
    /// 之前调用;重复调用只保留最后一个接收端。
    pub fn background_host(&mut self) -> tokio::sync::oneshot::Receiver<host::BackgroundHost> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.background_host_tx = Some(tx);
        rx
    }

    /// 声明 manifest 能力。
    pub fn capability(&mut self, cap: ExtensionCapability) -> &mut Self {
        self.registry.declare_capability(cap);
        self
    }

    /// Require an ingress feature before the host admits this worker.
    pub fn require_transport(&mut self, feature: TransportFeature) -> &mut Self {
        self.registry.require_transport(feature);
        self
    }

    /// 声明可发射的 custom event schema。
    pub fn custom_event(&mut self, event: crate::extension::CustomEventDeclaration) -> &mut Self {
        self.registry.declare_custom_event(event);
        self
    }

    /// Registers a custom-event subscription and its sequential handler.
    pub fn on_custom_event(
        &mut self,
        subscription: CustomEventSubscription,
        handler: CustomEventHandlerFn,
    ) -> Result<&mut Self, ErrorPayload> {
        self.registry.register_custom_event(subscription, handler)?;
        Ok(self)
    }

    /// 注册 tool：manifest 定义与 handler 一次完成，避免两处手动对齐。
    pub fn tool(
        &mut self,
        def: impl Into<ExtensionToolDefinition>,
        planner: ToolPlannerFn,
        handler: ToolHandlerFn,
    ) -> Result<&mut Self, ErrorPayload> {
        self.registry.register_tool(def.into(), planner, handler)?;
        Ok(self)
    }

    /// 注册模式可选的宿主事件 hook。
    ///
    /// 固定模式 hook 使用对应的 `on_*` 方法，避免声明一个运行时不会执行的模式。
    pub fn hook(
        &mut self,
        on: LifecycleEvent,
        mode: HookMode,
        handler: HookHandlerFn,
    ) -> Result<HookRegistration<'_>, ErrorPayload> {
        let index = self.registry.register_hook(on, mode, handler)?;
        Ok(self.hook_registration(index))
    }

    fn hook_registration(&mut self, hook_index: usize) -> HookRegistration<'_> {
        HookRegistration {
            worker: self,
            hook_index,
        }
    }

    /// 注册 tool input transform。该 hook 固定为 blocking。
    pub fn on_tool_input_transform(
        &mut self,
        handler: HookHandlerFn,
    ) -> Result<HookRegistration<'_>, ErrorPayload> {
        let index = self
            .registry
            .register_fixed_hook(LifecycleEvent::ToolInputTransform, handler)?;
        Ok(self.hook_registration(index))
    }

    /// 注册 PreToolUse 准入 hook。该 hook 固定为 blocking。
    pub fn on_pre_tool_use(
        &mut self,
        handler: HookHandlerFn,
    ) -> Result<HookRegistration<'_>, ErrorPayload> {
        let index = self
            .registry
            .register_fixed_hook(LifecycleEvent::PreToolUse, handler)?;
        Ok(self.hook_registration(index))
    }

    /// 注册 provider response observer。该 hook 固定为 advisory。
    pub fn on_after_provider_response(
        &mut self,
        handler: HookHandlerFn,
    ) -> Result<HookRegistration<'_>, ErrorPayload> {
        let index = self
            .registry
            .register_fixed_hook(LifecycleEvent::AfterProviderResponse, handler)?;
        Ok(self.hook_registration(index))
    }

    /// Register a stateful provider contribution prepare/acknowledge handler.
    ///
    /// The handler receives `phase = "prepare"` before a request and
    /// `phase = "acknowledge"` only after durable provider success.
    pub fn on_provider_contribution(
        &mut self,
        handler: HookHandlerFn,
    ) -> Result<HookRegistration<'_>, ErrorPayload> {
        let index = self
            .registry
            .register_fixed_hook(LifecycleEvent::ProviderContribution, handler)?;
        Ok(self.hook_registration(index))
    }

    /// 注册同步收集 prompt contributions 的 hook。
    pub fn on_prompt_build(
        &mut self,
        handler: HookHandlerFn,
    ) -> Result<HookRegistration<'_>, ErrorPayload> {
        let index = self
            .registry
            .register_fixed_hook(LifecycleEvent::PromptBuild, handler)?;
        Ok(self.hook_registration(index))
    }

    /// 注册 pre-compact 决策与 contributions hook。
    pub fn on_pre_compact(
        &mut self,
        handler: HookHandlerFn,
    ) -> Result<HookRegistration<'_>, ErrorPayload> {
        let index = self
            .registry
            .register_compact_hook(CompactEvent::PreCompact, handler)?;
        Ok(self.hook_registration(index))
    }

    /// 注册 durable rewrite 成功后的 post-compact 通知 hook。
    ///
    /// Handler 必须返回
    /// [`astrcode_s5r_runtime::wire::HandlerResult::ok`](astrcode_s5r_runtime::wire::HandlerResult::ok)；
    /// 宿主拒绝任何 contribution 或附带数据的结果。
    pub fn on_post_compact(
        &mut self,
        handler: HookHandlerFn,
    ) -> Result<HookRegistration<'_>, ErrorPayload> {
        let index = self
            .registry
            .register_compact_hook(CompactEvent::PostCompact, handler)?;
        Ok(self.hook_registration(index))
    }

    /// 注册 [`continue_after_stop`](crate::extension::ContinueAfterStopHandler) hook。
    ///
    /// `options.max_per_turn` 在线缆 manifest 中表示为一个数字：`-1` 为无限，
    /// 非负数为每 turn 上限。
    pub fn on_continue_after_stop(
        &mut self,
        options: ContinueAfterStopOptions,
        handler: HookHandlerFn,
    ) -> Result<HookRegistration<'_>, ErrorPayload> {
        let index = self
            .registry
            .register_continue_after_stop_hook(options, handler)?;
        Ok(self.hook_registration(index))
    }

    /// 注册 slash command。
    pub fn command(
        &mut self,
        command: crate::extension::SlashCommand,
        handler: CommandHandlerFn,
    ) -> Result<&mut Self, ErrorPayload> {
        self.registry.register_command(command, handler)?;
        Ok(self)
    }

    /// 注册 HTTP 路由；manifest 声明与 handler 保持同一数据源。
    pub fn http_route(
        &mut self,
        route: crate::extension::ExtensionHttpRoute,
        handler: HttpHandlerFn,
    ) -> Result<&mut Self, ErrorPayload> {
        self.registry.register_http_route(route, handler)?;
        Ok(self)
    }

    /// 注册工作台界面声明（可在侧边栏和工作台展示并托管扩展页面）。
    pub fn workbench_view(
        &mut self,
        view: crate::extension::WorkbenchView,
    ) -> Result<&mut Self, ErrorPayload> {
        self.registry.register_workbench_view(view)?;
        Ok(self)
    }

    /// 注册自定义配置视图投影 handler（服务宿主 `GET /api/extensions/{id}/config`）。
    pub fn on_config_view(&mut self, handler: ConfigViewHandlerFn) -> &mut Self {
        self.registry.register_config_view(handler);
        self
    }

    /// 注册自定义配置校验与合并 handler（服务宿主 `POST /api/extensions/{id}/config`）。
    pub fn on_config_update(&mut self, handler: ConfigUpdateHandlerFn) -> &mut Self {
        self.registry.register_config_update(handler);
        self
    }

    /// Runs this worker over the S5R 3.0 stdio transport.
    pub async fn run_stdio(mut self) -> Result<(), ErrorPayload> {
        use astrcode_s5r_runtime::{
            Peer as V3Peer, WorkerInitialization,
            wire::{FeatureName, PeerInfo as V3PeerInfo, frame::FrameError},
        };

        let extension_id = self.registry.extension_id().to_owned();
        let supported = BTreeSet::from([
            FeatureName::nested_invoke_v1(),
            FeatureName::extension_services_v1(),
            FeatureName::model_stream_v1(),
            FeatureName::custom_event_v1(),
            FeatureName::config_api_v1(),
        ]);
        let mut initialization = WorkerInitialization::new(self.registry.take_manifest());
        initialization.supported_features = supported;
        if !initialization.manifest.services.is_empty()
            || !initialization.manifest.service_dependencies.is_empty()
            || !initialization.manifest.service_permissions.is_empty()
        {
            initialization
                .required_features
                .insert(FeatureName::extension_services_v1());
        }
        if initialization.manifest.has_config_view || initialization.manifest.has_config_update {
            initialization
                .required_features
                .insert(FeatureName::config_api_v1());
        }
        let activation = self.activation.take();
        let shutdown = self.shutdown.take();
        let peer = V3Peer::new(
            ProcessStdioTransport::new(),
            V3PeerInfo {
                name: extension_id,
                version: Some(self.version),
            },
        )
        .accept(initialization)
        .await
        .map_err(v3_peer_error_to_payload)?
        .accept_activation(move |config| async move {
            match activation {
                Some(handler) => handler(config).await,
                None => Ok(()),
            }
        })
        .await
        .map_err(v3_peer_error_to_payload)?;
        let (handle, driver) = peer.into_runtime();
        if let Some(tx) = self.background_host_tx.take() {
            // 根部克隆:parent_invoke_id 为 None,宿主侧按 detached context 处理。
            let _ = tx.send(host::BackgroundHost::new(Arc::new(V3PeerHostApi::new(
                handle,
            ))));
        }
        let handler = Arc::new(V3WorkerInvokeHandler {
            registry: Arc::new(self.registry),
        });
        let driver_result = match driver.run(handler).await {
            Ok(()) => Ok(()),
            Err(astrcode_s5r_runtime::PeerError::Frame(FrameError::Io(error)))
                if error.kind() == io::ErrorKind::UnexpectedEof =>
            {
                Ok(())
            },
            Err(error) => Err(v3_peer_error_to_payload(error)),
        };
        run_shutdown_hook(shutdown, driver_result).await
    }
}

/// Runs the shutdown hook after the driver ends. Its error surfaces only when the driver
/// itself finished cleanly, keeping the driver's root-cause error authoritative.
async fn run_shutdown_hook(
    shutdown: Option<ShutdownHandler>,
    driver_result: Result<(), ErrorPayload>,
) -> Result<(), ErrorPayload> {
    let Some(shutdown) = shutdown else {
        return driver_result;
    };
    match (driver_result, shutdown().await) {
        (Ok(()), shutdown_result) => shutdown_result,
        (driver_result @ Err(_), _) => driver_result,
    }
}

type ErrorPayload = crate::wire::ErrorPayload;

struct V3WorkerInvokeHandler {
    registry: Arc<HandlerRegistry>,
}

#[async_trait::async_trait]
impl astrcode_s5r_runtime::PeerInvokeHandler for V3WorkerInvokeHandler {
    async fn invoke(
        &self,
        invocation: astrcode_s5r_runtime::InboundInvoke,
    ) -> Result<astrcode_s5r_runtime::InvocationResponse, ErrorPayload> {
        use astrcode_s5r_runtime::wire::{
            ModelStreamEvent,
            protocol::{
                CAP_CONFIG_UPDATE, CAP_CONFIG_VIEW, CAP_HANDLER_INVOKE, CAP_RUNTIME_PING,
                CONFORMANCE_HOST_ECHO, CONFORMANCE_NESTED, CONFORMANCE_STREAM, CONFORMANCE_UNARY,
                CONFORMANCE_UNKNOWN_ERROR, CONFORMANCE_WAIT_FOR_CANCEL,
            },
        };

        if invocation.request.operation == CAP_RUNTIME_PING {
            return Ok(astrcode_s5r_runtime::InvocationResponse::Unary(
                json!({ "ok": true }),
            ));
        }
        if invocation.request.operation == CAP_CONFIG_VIEW {
            let response = self
                .registry
                .dispatch_config_view(invocation.request.input, invocation.cancellation)
                .await?;
            let output = serde_json::to_value(response).map_err(|error| {
                ErrorPayload::new(
                    WireErrorCode::SerializationFailed,
                    format!("serialize S5R 3.0 config view response: {error}"),
                )
            })?;
            return Ok(astrcode_s5r_runtime::InvocationResponse::Unary(output));
        }
        if invocation.request.operation == CAP_CONFIG_UPDATE {
            let response = self
                .registry
                .dispatch_config_update(invocation.request.input, invocation.cancellation)
                .await?;
            let output = serde_json::to_value(response).map_err(|error| {
                ErrorPayload::new(
                    WireErrorCode::SerializationFailed,
                    format!("serialize S5R 3.0 config update response: {error}"),
                )
            })?;
            return Ok(astrcode_s5r_runtime::InvocationResponse::Unary(output));
        }
        match invocation.request.operation.as_str() {
            CONFORMANCE_UNARY => {
                return Ok(astrcode_s5r_runtime::InvocationResponse::Unary(
                    invocation.request.input,
                ));
            },
            CONFORMANCE_STREAM => {
                let output = invocation.request.input;
                let events = futures_util::stream::iter([
                    ModelStreamEvent::Started,
                    ModelStreamEvent::ContentDelta {
                        content: "first".into(),
                    },
                    ModelStreamEvent::ContentDelta {
                        content: "second".into(),
                    },
                    ModelStreamEvent::Completed { output },
                ]);
                return Ok(astrcode_s5r_runtime::InvocationResponse::Stream(Box::pin(
                    events,
                )));
            },
            CONFORMANCE_NESTED => {
                let output = invocation
                    .nested
                    .invoke(CONFORMANCE_HOST_ECHO, invocation.request.input)
                    .await
                    .map_err(|error| {
                        ErrorPayload::new(WireErrorCode::NestedFailed, error.to_string())
                    })?;
                return Ok(astrcode_s5r_runtime::InvocationResponse::Unary(output));
            },
            CONFORMANCE_WAIT_FOR_CANCEL => {
                invocation.cancellation.cancelled().await;
                return Err(ErrorPayload::new(
                    WireErrorCode::Cancelled,
                    "conformance invocation cancelled",
                ));
            },
            CONFORMANCE_UNKNOWN_ERROR => {
                return Err(ErrorPayload {
                    code: "future_conformance_error".into(),
                    message: "unknown error code preservation probe".into(),
                    hint: None,
                    retryable: false,
                    details: None,
                });
            },
            _ => {},
        }
        if invocation.request.operation != CAP_HANDLER_INVOKE {
            return Err(ErrorPayload::new(
                WireErrorCode::UnknownCapability,
                format!(
                    "worker does not handle capability {}",
                    invocation.request.operation
                ),
            ));
        }
        let token = invocation.cancellation;
        let host_api: Arc<dyn host::HostApi> = Arc::new(V3PeerHostApi::new(invocation.nested));
        let result = with_host_api(
            host_api,
            self.registry
                .dispatch_invoke(invocation.request.input, token),
        )
        .await?;
        let output = serde_json::to_value(result).map_err(|error| {
            ErrorPayload::new(
                WireErrorCode::SerializationFailed,
                format!("serialize S5R 3.0 handler result: {error}"),
            )
        })?;
        Ok(astrcode_s5r_runtime::InvocationResponse::Unary(output))
    }
}

fn v3_peer_error_to_payload(error: astrcode_s5r_runtime::PeerError) -> ErrorPayload {
    match error {
        astrcode_s5r_runtime::PeerError::Remote(error) => error,
        error => ErrorPayload::new(WireErrorCode::Transport, error.to_string()),
    }
}

pub fn tool_text(content: impl Into<String>, is_error: bool) -> HandlerResult {
    HandlerResult::effect(
        HandlerEffect::ToolOutcome,
        json!({
            "content": content.into(),
            "is_error": is_error,
        }),
    )
}


#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    fn failing_shutdown(message: &'static str) -> Option<ShutdownHandler> {
        Some(Box::new(move || {
            Box::pin(async move { Err(ErrorPayload::new(WireErrorCode::InternalError, message)) })
        }))
    }

    #[tokio::test]
    async fn shutdown_hook_error_surfaces_only_after_clean_driver_exit() {
        let result = run_shutdown_hook(failing_shutdown("flush failed"), Ok(())).await;
        assert_eq!(result.unwrap_err().message, "flush failed");

        let result = run_shutdown_hook(
            failing_shutdown("flush failed"),
            Err(ErrorPayload::new(WireErrorCode::Transport, "driver failed")),
        )
        .await;
        assert_eq!(result.unwrap_err().message, "driver failed");

        assert!(run_shutdown_hook(None, Ok(())).await.is_ok());
    }

    #[tokio::test]
    async fn shutdown_hook_runs_even_when_driver_failed() {
        let ran = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&ran);
        let shutdown: Option<ShutdownHandler> = Some(Box::new(move || {
            Box::pin(async move {
                observed.store(true, Ordering::SeqCst);
                Ok(())
            })
        }));
        let result = run_shutdown_hook(
            shutdown,
            Err(ErrorPayload::new(WireErrorCode::Transport, "driver failed")),
        )
        .await;
        assert_eq!(result.unwrap_err().message, "driver failed");
        assert!(ran.load(Ordering::SeqCst));
    }

    #[test]
    fn hook_registration_guard_modifies_and_preserves_chaining() {
        use astrcode_s5r_runtime::wire::manifest::ManifestHook;

        let mut worker = Worker::new("test-extension", "0.1.0");
        let handler =
            || hook_handler(|_| async { Ok(HandlerResult::effect(HandlerEffect::Ok, json!({}))) });

        worker
            .on_pre_tool_use(handler())
            .unwrap()
            .priority(5)
            .unwrap()
            .tools(["shell", "write"])
            .unwrap();
        worker
            .on_pre_compact(handler())
            .unwrap()
            .priority(3)
            .unwrap();
        // guard 实现 DerefMut,注册后可以继续声明其他内容。
        worker
            .hook(LifecycleEvent::TurnEnd, HookMode::NonBlocking, handler())
            .unwrap()
            .capability(ExtensionCapability::WorkspaceRead);

        let manifest = worker.registry.manifest();
        assert_eq!(manifest.hooks[0].priority(), Some(5));
        assert!(
            matches!(&manifest.hooks[0], ManifestHook::PreToolUse(payload) if payload.tools == Some(vec!["shell".to_owned(), "write".to_owned()]))
        );
        assert_eq!(manifest.hooks[1].priority(), Some(3));

        let error = worker
            .on_prompt_build(handler())
            .unwrap()
            .tools(["shell"])
            .err()
            .expect("prompt_build must reject a tool target");
        assert_eq!(
            error.code_enum(),
            Some(crate::WireErrorCode::InvalidHookRegistration)
        );
    }

    #[tokio::test]
    async fn config_handlers_mark_manifest_flags_and_dispatch_roundtrip() {
        let mut worker = Worker::new("cfg-worker", "0.1.0");
        assert!(!worker.registry.manifest().has_config_view);
        assert!(!worker.registry.manifest().has_config_update);

        worker
            .on_config_view(config_view_handler(|raw, enabled| async move {
                Ok(json!({ "enabled": enabled, "seen": raw }))
            }))
            .on_config_update(config_update_handler(
                |mut current, patch, currently_enabled| async move {
                    if let Some(map) = current.as_object_mut() {
                        map.insert("patched".into(), patch);
                    }
                    Ok((
                        current,
                        crate::extension::ExtensionConfigUpdate {
                            enabled: Some(!currently_enabled),
                            warning: Some("toggled".into()),
                        },
                    ))
                },
            ));

        assert!(worker.registry.manifest().has_config_view);
        assert!(worker.registry.manifest().has_config_update);

        let view = worker
            .registry
            .dispatch_config_view(
                json!({ "raw": { "k": 1 }, "enabled": true }),
                CancelToken::default(),
            )
            .await
            .unwrap();
        assert_eq!(view.view, json!({ "enabled": true, "seen": { "k": 1 } }));

        let updated = worker
            .registry
            .dispatch_config_update(
                json!({
                    "current": { "old": true },
                    "patch": { "new": 2 },
                    "currently_enabled": true
                }),
                CancelToken::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            updated.updated,
            json!({ "old": true, "patched": { "new": 2 } })
        );
        assert_eq!(updated.enabled, Some(false));
        assert_eq!(updated.warning.as_deref(), Some("toggled"));
    }
}
