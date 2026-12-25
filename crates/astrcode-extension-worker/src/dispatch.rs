//! S5R 3.0 transport driver and `PeerInvokeHandler` dispatcher for `impl Extension`.

use std::{collections::BTreeSet, path::PathBuf, sync::Arc, time::Duration};

use astrcode_extension_sdk::{
    config::ModelSelection,
    extension::{
        Extension, ExtensionHttpRequest, PreparedProviderEffect, ProviderContributionId,
        ProviderRequestId, StopReason,
        internal::{
            ContinueAfterStopPayload, HookInput, LifecyclePayload, PostCompactPayload,
            PostToolUsePayload, PreCompactPayload, PreToolUsePayload, PromptBuildPayload,
            ProviderPayload, ProviderRequestErrorPayload, RuntimeHookCallContext,
            RuntimeProviderSettlementContext, UserMessageEnvelopePayload, activate_extension_tasks,
            author_hook_context, author_provider_settlement_context, cancel_extension_tasks,
            command_completion_context, command_context, extension_config, extension_start_context,
            extension_stop_context, retain_call_cancellation, service_context,
            suspended_extension_tasks, tool_context, tool_plan_context, wait_extension_tasks,
        },
    },
    host::HostOperation,
    permission::ApprovalMode,
    types::{SessionId, ToolCallId},
    wire::{WireErrorCode, service::ServiceInvocation},
};
use astrcode_s5r_runtime::{
    InboundInvoke, InvocationCancellation, InvocationResponse, Peer as V3Peer, PeerInvokeHandler,
    WorkerInitialization,
    s5r::{
        ToolInvocationPhase, ToolInvocationRequest, ToolPlanDto,
        hooks::{
            ContinueAfterStopHookInput, LifecycleHookInput, PostCompactHookInput,
            PostToolUseHookInput, PreCompactHookInput, PromptBuildHookInput,
            ProviderContributionHookInput, ProviderHookInput, ProviderRequestErrorHookInput,
            ToolUseHookInput, UserMessageEnvelopeHookInput, prompt_contributions_to_wire,
            provider_contribution_to_wire,
        },
    },
    wire::{
        ConfigUpdateRequest, ConfigUpdateResponse, ConfigViewRequest, ConfigViewResponse,
        FeatureName, FrameTransport, HandlerEffect, HandlerInvokeRequest, HandlerKind,
        HandlerResult, PeerInfo as V3PeerInfo, ProviderContributionData,
        ProviderContributionEffect, ToolOutcome,
        frame::FrameError,
        manifest::ManifestHook,
        protocol::{
            CAP_CONFIG_UPDATE, CAP_CONFIG_VIEW, CAP_HANDLER_INVOKE, CAP_RUNTIME_PING, ErrorPayload,
        },
    },
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    error::{extension_error_to_payload, peer_error_to_payload, serialize_error},
    host::{
        DeferredPeerHostApi, HostApi, V3PeerHostApi, build_call_context, parse_host_operations,
    },
    manifest::{CompiledHook, CompiledWorker, compile_extension},
};

const STARTUP_TASK_SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

pub(crate) async fn run_transport<T, E>(transport: T, extension: E) -> Result<(), ErrorPayload>
where
    T: FrameTransport + 'static,
    E: Extension + 'static,
{
    run_transport_until(
        transport,
        extension,
        tokio_util::sync::CancellationToken::new(),
    )
    .await
}

pub(crate) async fn run_transport_until<T, E>(
    transport: T,
    extension: E,
    shutdown: tokio_util::sync::CancellationToken,
) -> Result<(), ErrorPayload>
where
    T: FrameTransport + 'static,
    E: Extension + 'static,
{
    let compiled = Arc::new(compile_extension(&extension)?);
    let supported_features = BTreeSet::from([
        FeatureName::nested_invoke_v1(),
        FeatureName::extension_services_v1(),
        FeatureName::model_stream_v1(),
        FeatureName::config_api_v1(),
        FeatureName::provider_rewrite_v1(),
    ]);
    let mut initialization = WorkerInitialization::new(compiled.manifest.clone());
    initialization.supported_features = supported_features;
    if !initialization.manifest.services.is_empty()
        || !initialization.manifest.service_dependencies.is_empty()
        || !initialization.manifest.service_permissions.is_empty()
    {
        initialization
            .required_features
            .insert(FeatureName::extension_services_v1());
    }
    if initialization
        .manifest
        .hooks
        .iter()
        .any(|hook| matches!(hook, ManifestHook::ProviderRequestError(_)))
    {
        initialization
            .required_features
            .insert(FeatureName::provider_rewrite_v1());
    }

    let extension = Arc::new(extension);
    let peer = tokio::select! {
        biased;
        () = shutdown.cancelled() => return Ok(()),
        result = V3Peer::new(
            transport,
            V3PeerInfo {
                name: compiled.extension_id.clone(),
                version: Some(compiled.version.clone()),
            },
        )
        .accept(initialization) => result.map_err(peer_error_to_payload)?,
    };

    let available_operations = parse_host_operations(peer.host_operations());
    let deferred_host = Arc::new(DeferredPeerHostApi::new());
    let tasks = suspended_extension_tasks(&compiled.extension_id);

    let start_ext = Arc::clone(&extension);
    let start_compiled = Arc::clone(&compiled);
    let start_ops = available_operations.clone();
    let start_tasks = tasks.clone();
    let start_host: Arc<dyn HostApi> = Arc::clone(&deferred_host) as Arc<dyn HostApi>;
    let start_entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let start_entered_flag = Arc::clone(&start_entered);

    let activation = peer.accept_activation(move |config| async move {
        start_ext
            .validate_config(&extension_config(
                &start_compiled.extension_id,
                config.clone(),
            ))
            .map_err(extension_error_to_payload)?;
        let call = retain_call_cancellation(build_call_context(
            &start_compiled,
            &start_ops,
            start_host,
            start_tasks.cancellation(),
            false,
            false,
        ));
        let ctx = extension_start_context(
            call,
            start_tasks,
            extension_config(&start_compiled.extension_id, config),
            None,
        );
        start_entered_flag.store(true, std::sync::atomic::Ordering::Release);
        start_ext
            .start(ctx)
            .await
            .map_err(extension_error_to_payload)
    });

    let activation_outcome = tokio::select! {
        biased;
        () = shutdown.cancelled() => Ok(None),
        result = activation => result.map(Some).map_err(peer_error_to_payload),
    };
    let peer = match activation_outcome {
        Ok(Some(peer)) => peer,
        Ok(None) | Err(_) => {
            cancel_extension_tasks(&tasks);
            let _ = wait_extension_tasks(&tasks, STARTUP_TASK_SHUTDOWN_GRACE).await;
            if start_entered.load(std::sync::atomic::Ordering::Acquire) {
                let _ = extension
                    .stop(extension_stop_context(StopReason::StartupFailed))
                    .await;
            }
            return activation_outcome.map(|_| ());
        },
    };

    let (handle, driver) = peer.into_runtime();
    deferred_host.set_peer(handle);
    activate_extension_tasks(&tasks);

    let handler = Arc::new(V3WorkerInvokeHandler {
        extension: Arc::clone(&extension),
        compiled,
        available_operations,
    });
    let driver_result = match driver.run_until(handler, shutdown).await {
        Ok(()) | Err(astrcode_s5r_runtime::PeerError::Frame(FrameError::Closed)) => Ok(()),
        Err(error) => Err(peer_error_to_payload(error)),
    };

    cancel_extension_tasks(&tasks);
    let _ = wait_extension_tasks(&tasks, STARTUP_TASK_SHUTDOWN_GRACE).await;
    let stop_result = extension
        .stop(extension_stop_context(StopReason::Shutdown))
        .await
        .map_err(extension_error_to_payload);
    match (driver_result, stop_result) {
        (Ok(()), stop_result) => stop_result,
        (driver_result @ Err(_), _) => driver_result,
    }
}

struct V3WorkerInvokeHandler<E> {
    extension: Arc<E>,
    compiled: Arc<CompiledWorker>,
    available_operations: Vec<HostOperation>,
}

#[async_trait::async_trait]
impl<E: Extension + 'static> PeerInvokeHandler for V3WorkerInvokeHandler<E> {
    async fn invoke(&self, invocation: InboundInvoke) -> Result<InvocationResponse, ErrorPayload> {
        let operation = invocation.request.operation.as_str();
        match operation {
            CAP_RUNTIME_PING => Ok(InvocationResponse::Unary(json!({ "ok": true }))),
            CAP_CONFIG_VIEW => self.handle_config_view(invocation).await,
            CAP_CONFIG_UPDATE => self.handle_config_update(invocation).await,
            _ => {
                #[cfg(any(test, feature = "testing"))]
                if let Some(response) = handle_conformance_probe(&invocation).await? {
                    return Ok(response);
                }
                if operation != CAP_HANDLER_INVOKE {
                    return Err(ErrorPayload::new(
                        WireErrorCode::UnknownCapability,
                        format!("worker does not handle capability {operation}"),
                    ));
                }
                self.handle_handler_invoke(invocation).await
            },
        }
    }
}

#[cfg(any(test, feature = "testing"))]
async fn handle_conformance_probe(
    invocation: &InboundInvoke,
) -> Result<Option<InvocationResponse>, ErrorPayload> {
    use astrcode_s5r_runtime::wire::{
        ModelStreamEvent,
        protocol::{
            CONFORMANCE_HOST_ECHO, CONFORMANCE_NESTED, CONFORMANCE_STREAM, CONFORMANCE_UNARY,
            CONFORMANCE_UNKNOWN_ERROR, CONFORMANCE_WAIT_FOR_CANCEL,
        },
    };

    match invocation.request.operation.as_str() {
        CONFORMANCE_UNARY => Ok(Some(InvocationResponse::Unary(
            invocation.request.input.clone(),
        ))),
        CONFORMANCE_STREAM => {
            let output = invocation.request.input.clone();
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
            Ok(Some(InvocationResponse::Stream(Box::pin(events))))
        },
        CONFORMANCE_NESTED => {
            let output = invocation
                .nested
                .invoke(CONFORMANCE_HOST_ECHO, invocation.request.input.clone())
                .await
                .map_err(|error| {
                    ErrorPayload::new(WireErrorCode::NestedFailed, error.to_string())
                })?;
            Ok(Some(InvocationResponse::Unary(output)))
        },
        CONFORMANCE_WAIT_FOR_CANCEL => {
            invocation.cancellation.cancelled().await;
            Err(ErrorPayload::new(
                WireErrorCode::Cancelled,
                "conformance invocation cancelled",
            ))
        },
        CONFORMANCE_UNKNOWN_ERROR => Err(ErrorPayload {
            code: "future_conformance_error".into(),
            message: "unknown error code preservation probe".into(),
            hint: None,
            retryable: false,
            details: None,
        }),
        _ => Ok(None),
    }
}

impl<E: Extension + 'static> V3WorkerInvokeHandler<E> {
    async fn handle_config_view(
        &self,
        invocation: InboundInvoke,
    ) -> Result<InvocationResponse, ErrorPayload> {
        ensure_not_cancelled(&invocation.cancellation, "config view")?;
        let request: ConfigViewRequest =
            parse_json("config view request", invocation.request.input)?;
        let Some(view) = self
            .extension
            .config_view(&request.raw, request.enabled)
            .await
        else {
            return Err(ErrorPayload::new(
                WireErrorCode::UnknownCapability,
                "worker does not implement config_view",
            ));
        };
        let output = serde_json::to_value(ConfigViewResponse { view })
            .map_err(|e| serialize_error("config view response", e))?;
        Ok(InvocationResponse::Unary(output))
    }

    async fn handle_config_update(
        &self,
        invocation: InboundInvoke,
    ) -> Result<InvocationResponse, ErrorPayload> {
        ensure_not_cancelled(&invocation.cancellation, "config update")?;
        let mut request: ConfigUpdateRequest =
            parse_json("config update request", invocation.request.input)?;
        let Some(outcome) = self
            .extension
            .apply_config_update(
                &mut request.current,
                &request.patch,
                request.currently_enabled,
            )
            .await
        else {
            return Err(ErrorPayload::new(
                WireErrorCode::UnknownCapability,
                "worker does not implement apply_config_update",
            ));
        };
        let update = outcome.map_err(extension_error_to_payload)?;
        let output = serde_json::to_value(ConfigUpdateResponse {
            updated: request.current,
            enabled: update.enabled,
            warning: update.warning,
        })
        .map_err(|e| serialize_error("config update response", e))?;
        Ok(InvocationResponse::Unary(output))
    }

    async fn handle_handler_invoke(
        &self,
        invocation: InboundInvoke,
    ) -> Result<InvocationResponse, ErrorPayload> {
        ensure_not_cancelled(&invocation.cancellation, "handler")?;
        let request: HandlerInvokeRequest =
            parse_json("handler invocation", invocation.request.input)?;
        let (owner, kind, name) = request.handler_id.parts().ok_or_else(|| {
            ErrorPayload::new(
                WireErrorCode::InvalidInput,
                format!("invalid handler id: {}", request.handler_id),
            )
        })?;
        if owner != self.compiled.extension_id {
            return Err(ErrorPayload::new(
                WireErrorCode::UnknownHandler,
                format!("unknown handler: {}", request.handler_id),
            ));
        }

        let api: Arc<dyn HostApi> = Arc::new(V3PeerHostApi::new(invocation.nested));
        let result = match kind {
            HandlerKind::Tool => {
                self.dispatch_tool(name, request.event, &invocation.cancellation, api)
                    .await?
            },
            HandlerKind::Hook => {
                self.dispatch_hook(name, request.event, &invocation.cancellation, api)
                    .await?
            },
            HandlerKind::Command => {
                self.dispatch_command(name, request.event, &invocation.cancellation, api)
                    .await?
            },
            HandlerKind::Service => {
                self.dispatch_service(name, request.event, &invocation.cancellation, api)
                    .await?
            },
            HandlerKind::Http => {
                self.dispatch_http(name, request.event, &invocation.cancellation, api)
                    .await?
            },
        };
        let output =
            serde_json::to_value(result).map_err(|e| serialize_error("handler result", e))?;
        Ok(InvocationResponse::Unary(output))
    }

    fn build_scoped_call(
        &self,
        api: Arc<dyn HostApi>,
        cancellation: &InvocationCancellation,
        session_context_available: bool,
        workspace_context_available: bool,
    ) -> astrcode_extension_sdk::extension::ExtensionCallContext {
        build_call_context(
            &self.compiled,
            &self.available_operations,
            api,
            cancellation.cancellation_token().child_token(),
            session_context_available,
            workspace_context_available,
        )
    }

    async fn dispatch_tool(
        &self,
        name: &str,
        event: Value,
        cancellation: &InvocationCancellation,
        api: Arc<dyn HostApi>,
    ) -> Result<HandlerResult, ErrorPayload> {
        let handler = self.compiled.tools.get(name).ok_or_else(|| {
            ErrorPayload::new(
                WireErrorCode::UnknownHandler,
                format!("unknown tool: {name}"),
            )
        })?;
        let invocation: ToolInvocationRequest = parse_json("tool invocation", event)?;
        require_non_empty(&invocation.scope.session_id, "tool", "session_id")?;
        require_non_empty(&invocation.scope.working_dir, "tool", "working_dir")?;

        match invocation.phase {
            ToolInvocationPhase::Plan => {
                let ctx = tool_plan_context(
                    &self.compiled.extension_id,
                    SessionId::new(invocation.scope.session_id),
                    invocation.scope.turn_id,
                    PathBuf::from(invocation.scope.working_dir),
                    name,
                    invocation.scope.tool_call_id,
                    invocation.arguments,
                    cancellation.cancellation_token().child_token(),
                );
                let plan = handler
                    .plan(ctx)
                    .await
                    .map_err(extension_error_to_payload)?;
                let data = serde_json::to_value(ToolPlanDto::from(&plan))
                    .map_err(|e| serialize_error("tool plan", e))?;
                Ok(HandlerResult::effect(HandlerEffect::ToolPlan, data))
            },
            ToolInvocationPhase::Execute => {
                let call = self.build_scoped_call(api, cancellation, true, true);
                let ctx = tool_context(
                    call,
                    SessionId::new(invocation.scope.session_id),
                    invocation.scope.turn_id,
                    PathBuf::from(invocation.scope.working_dir),
                    name,
                    invocation.scope.tool_call_id,
                    invocation.arguments,
                    None,
                    Vec::new(),
                );
                let result = handler
                    .execute(ctx)
                    .await
                    .map_err(extension_error_to_payload)?;
                let (tool_result, discovered_tools) = result.into_parts();
                if !discovered_tools.is_empty() {
                    return Err(ErrorPayload::new(
                        WireErrorCode::Unsupported,
                        "discovered_tools is not supported over S5R",
                    ));
                }
                let data = serde_json::to_value(ToolOutcome {
                    content: tool_result.content,
                    is_error: tool_result.is_error,
                    metadata: tool_result.metadata,
                })
                .map_err(|e| serialize_error("tool outcome", e))?;
                Ok(HandlerResult::effect(HandlerEffect::ToolOutcome, data))
            },
        }
    }

    async fn dispatch_hook(
        &self,
        name: &str,
        event: Value,
        cancellation: &InvocationCancellation,
        api: Arc<dyn HostApi>,
    ) -> Result<HandlerResult, ErrorPayload> {
        let hook = self.compiled.hooks.get(name).ok_or_else(|| {
            ErrorPayload::new(
                WireErrorCode::UnknownHandler,
                format!("unknown hook: {name}"),
            )
        })?;
        let raw_input = event.get("input").cloned().unwrap_or(event);
        let call = self.build_scoped_call(api, cancellation, true, true);

        macro_rules! run_hook {
            ($handler:expr, $method:ident, $rt:expr) => {{
                let rt = $rt;
                $handler
                    .$method(author_hook_context(call, &rt))
                    .await
                    .map_err(extension_error_to_payload)?
            }};
            ($handler:expr, $input_ty:ty => | $input:ident | $payload:expr) => {{
                let $input: $input_ty = parse_json("hook input", raw_input)?;
                let rt_call = hook_call_ctx(&$input.session_id, &$input.working_dir, $input.model)?;
                run_hook!($handler, handle, HookInput::new(rt_call, $payload))
            }};
        }

        match hook {
            CompiledHook::ToolInputTransform(handler) => {
                let input: ToolUseHookInput = parse_json("hook input", raw_input)?;
                Ok(HandlerResult::from(run_hook!(
                    handler,
                    transform,
                    pre_tool_use_runtime_ctx(input)?
                )))
            },
            CompiledHook::PreToolUse(handler) => {
                let input: ToolUseHookInput = parse_json("hook input", raw_input)?;
                Ok(HandlerResult::from(run_hook!(
                    handler,
                    handle,
                    pre_tool_use_runtime_ctx(input)?
                )))
            },
            CompiledHook::PostToolUse(handler) => Ok(HandlerResult::from(run_hook!(
                handler,
                PostToolUseHookInput => |input| PostToolUsePayload::new(
                    ToolCallId::new(input.tool_call_id),
                    input.tool_name,
                    input.tool_input,
                    input.tool_result,
                )
            ))),
            CompiledHook::BeforeProviderRequest(handler) => Ok(HandlerResult::from(run_hook!(
                handler,
                ProviderHookInput => |input| ProviderPayload::new(
                    ProviderRequestId::new(input.request_id),
                    share_messages(input.messages),
                )
                .with_tools(input.tools)
                .with_candidate_models(input.candidate_models.into_iter().map(Into::into).collect())
                .with_max_output_tokens(input.max_output_tokens)
            ))),
            CompiledHook::AfterProviderResponse(handler) => {
                run_hook!(
                    handler,
                    ProviderHookInput => |input| ProviderPayload::new(
                        ProviderRequestId::new(input.request_id),
                        share_messages(input.messages),
                    )
                    .with_response_meta(input.response_usage, input.response_finish_reason)
                );
                Ok(HandlerResult::ok())
            },
            CompiledHook::ProviderRequestError(handler) => Ok(HandlerResult::from(run_hook!(
                handler,
                ProviderRequestErrorHookInput => |input| ProviderRequestErrorPayload::new(
                    ProviderRequestId::new(input.request_id),
                    input.attempt,
                    input.error,
                    share_messages(input.messages),
                    input.tools,
                    input.candidate_models.into_iter().map(Into::into).collect(),
                )
            ))),
            CompiledHook::ProviderContribution(handler) => {
                match parse_json::<ProviderContributionHookInput>("hook input", raw_input)? {
                    ProviderContributionHookInput::Prepare {
                        request_id,
                        session_id,
                        working_dir,
                        model,
                        messages,
                    } => {
                        let rt_call = hook_call_ctx(&session_id, &working_dir, model)?;
                        let payload = ProviderPayload::new(
                            ProviderRequestId::new(request_id),
                            share_messages(messages),
                        );
                        let prepared =
                            run_hook!(handler, prepare, HookInput::new(rt_call, payload));
                        let wire_data = prepared.map(|contribution| {
                            let (id, effect) = contribution.into_parts();
                            ProviderContributionData {
                                contribution_id: id.as_str().to_owned(),
                                effect: match effect {
                                    PreparedProviderEffect::Unchanged => {
                                        ProviderContributionEffect::Unchanged {}
                                    },
                                    PreparedProviderEffect::ReplaceMessages(messages) => {
                                        ProviderContributionEffect::ReplaceMessages { messages }
                                    },
                                    PreparedProviderEffect::AppendMessages(messages) => {
                                        ProviderContributionEffect::AppendMessages { messages }
                                    },
                                },
                            }
                        });
                        provider_contribution_to_wire(wire_data)
                    },
                    ProviderContributionHookInput::Acknowledge {
                        request_id,
                        contribution_id,
                        session_id,
                        working_dir,
                        model,
                        assistant_message_id,
                    } => {
                        let rt_call = hook_call_ctx(&session_id, &working_dir, model)?;
                        let rt = RuntimeProviderSettlementContext::new(
                            rt_call,
                            astrcode_extension_sdk::extension::internal::ProviderSettlementRuntimePayload::new(
                                ProviderRequestId::new(request_id),
                                assistant_message_id.map(astrcode_extension_sdk::types::MessageId::new),
                            ),
                        );
                        handler
                            .acknowledge(author_provider_settlement_context(
                                call,
                                &rt,
                                ProviderContributionId::new(contribution_id),
                            ))
                            .await
                            .map_err(extension_error_to_payload)?;
                        Ok(HandlerResult::ok())
                    },
                }
            },
            CompiledHook::PromptBuild(handler) => {
                let contributions = run_hook!(
                    handler,
                    PromptBuildHookInput => |_input| PromptBuildPayload::new(Vec::new())
                );
                prompt_contributions_to_wire(contributions)
            },
            CompiledHook::PreCompact(handler) => HandlerResult::try_from(run_hook!(
                handler,
                PreCompactHookInput => |input| PreCompactPayload::new(
                    input.trigger,
                    input.source_messages,
                    input.retained_file_limit,
                )
            )),
            CompiledHook::PostCompact(handler) => {
                run_hook!(
                    handler,
                    PostCompactHookInput => |input| PostCompactPayload::new(
                        input.trigger,
                        input.message_count,
                        input.pre_tokens,
                        input.post_tokens,
                        input.summary,
                    )
                );
                Ok(HandlerResult::ok())
            },
            CompiledHook::ContinueAfterStop(handler) => Ok(HandlerResult::from(run_hook!(
                handler,
                ContinueAfterStopHookInput => |input| ContinueAfterStopPayload::new(
                    input.assistant_text,
                    input.finish_reason,
                    input.continuations_this_turn,
                )
            ))),
            CompiledHook::UserMessageEnvelope(handler) => Ok(HandlerResult::from(run_hook!(
                handler,
                UserMessageEnvelopeHookInput => |input| UserMessageEnvelopePayload::new(
                    input.text,
                    input.attachments.into_iter().map(Into::into).collect(),
                )
            ))),
            CompiledHook::Lifecycle(handler) => Ok(HandlerResult::from(run_hook!(
                handler,
                LifecycleHookInput => |input| {
                    let mut payload = LifecyclePayload::new(input.last_exchange.map(Into::into))
                        .for_step_start(input.mid_turn_user_messages_synced);
                    if let Some(metadata) = input.metadata {
                        payload = payload.with_metadata(metadata);
                    }
                    if let Some(step_index) = input.step_index {
                        payload = payload.with_step_index(step_index);
                    }
                    if let Some(attempt) = input.attempt {
                        payload = payload.with_attempt(attempt);
                    }
                    if let Some(reason) = input.step_end_reason {
                        payload = payload.with_step_end_reason(reason);
                    }
                    if let Some(reason) = input.turn_end_reason {
                        payload = payload.with_turn_end_reason(reason);
                    }
                    if let Some(step_count) = input.turn_step_count {
                        payload = payload.with_turn_step_count(step_count);
                    }
                    payload
                }
            ))),
        }
    }

    async fn dispatch_command(
        &self,
        name: &str,
        event: Value,
        cancellation: &InvocationCancellation,
        api: Arc<dyn HostApi>,
    ) -> Result<HandlerResult, ErrorPayload> {
        let handler = self.compiled.commands.get(name).ok_or_else(|| {
            ErrorPayload::new(
                WireErrorCode::UnknownHandler,
                format!("unknown command: {name}"),
            )
        })?;
        let command_event: CommandWireEvent = parse_json("command invocation", event)?;
        let (input, cursor) = command_event.into_parts(name)?;
        require_non_empty(&input.session_id, "command", "session_id")?;
        require_non_empty(&input.working_dir, "command", "working_dir")?;

        let call = self.build_scoped_call(api, cancellation, true, true);
        let cmd_ctx = command_context(
            call,
            SessionId::new(input.session_id),
            None,
            PathBuf::from(input.working_dir),
            input.model,
            input.command_name,
            input.argument,
        );
        let data = match cursor {
            None => {
                let result = handler
                    .execute(cmd_ctx)
                    .await
                    .map_err(extension_error_to_payload)?;
                serde_json::to_value(result).map_err(|e| serialize_error("command result", e))?
            },
            Some(cursor) => {
                let completions = handler
                    .complete(command_completion_context(cmd_ctx, cursor))
                    .await
                    .map_err(extension_error_to_payload)?;
                serde_json::to_value(completions)
                    .map_err(|e| serialize_error("command completions", e))?
            },
        };
        Ok(HandlerResult::effect(HandlerEffect::Ok, data))
    }

    async fn dispatch_service(
        &self,
        name: &str,
        event: Value,
        cancellation: &InvocationCancellation,
        api: Arc<dyn HostApi>,
    ) -> Result<HandlerResult, ErrorPayload> {
        let handler =
            self.compiled.services.get(name).ok_or_else(|| {
                ErrorPayload::new(WireErrorCode::UnknownHandler, "unknown service")
            })?;
        let request: ServiceInvocation = parse_json("service invocation", event)?;
        let call = self.build_scoped_call(
            api,
            cancellation,
            request.session_id.is_some(),
            request.working_dir.is_some(),
        );
        let ctx = service_context(
            call,
            request.caller_extension_id,
            request.working_dir.map(PathBuf::from),
            request.session_id,
        );
        let output = handler
            .invoke(ctx, request.input)
            .await
            .map_err(ErrorPayload::from)?;
        Ok(HandlerResult::effect(HandlerEffect::Ok, output))
    }

    async fn dispatch_http(
        &self,
        name: &str,
        event: Value,
        cancellation: &InvocationCancellation,
        api: Arc<dyn HostApi>,
    ) -> Result<HandlerResult, ErrorPayload> {
        let entry = self.compiled.http_routes.get(name).ok_or_else(|| {
            ErrorPayload::new(
                WireErrorCode::UnknownHandler,
                format!("unknown HTTP route: {name}"),
            )
        })?;
        let request: ExtensionHttpRequest = parse_json("HTTP request payload", event)?;
        let call = self.build_scoped_call(api, cancellation, false, false);
        let ctx = astrcode_extension_sdk::extension::internal::http_context(
            call,
            entry.route.clone(),
            request,
            None,
        );
        let response = entry
            .handler
            .handle(ctx)
            .await
            .map_err(extension_error_to_payload)?;
        let data =
            serde_json::to_value(response).map_err(|e| serialize_error("HTTP response", e))?;
        Ok(HandlerResult::effect(HandlerEffect::HttpResponse, data))
    }
}

#[derive(Deserialize)]
#[serde(tag = "on", rename_all = "snake_case", deny_unknown_fields)]
enum CommandWireEvent {
    Command {
        #[serde(default)]
        name: Option<String>,
        input: CommandWireInput,
    },
    CommandComplete {
        #[serde(default)]
        name: Option<String>,
        input: CommandCompletionWireInput,
    },
}

impl CommandWireEvent {
    fn into_parts(
        self,
        handler_name: &str,
    ) -> Result<(CommandWireInput, Option<usize>), ErrorPayload> {
        let (event_name, input, cursor) = match self {
            Self::Command { name, input } => (name, input, None),
            Self::CommandComplete { name, input } => (
                name,
                CommandWireInput {
                    command_name: input.command_name,
                    argument: input.argument,
                    working_dir: input.working_dir,
                    session_id: input.session_id,
                    model: input.model,
                },
                Some(input.cursor),
            ),
        };
        if let Some(event_name) = event_name
            && event_name != input.command_name
        {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                format!(
                    "command event name {event_name} does not match input command_name {}",
                    input.command_name
                ),
            ));
        }
        if input.command_name != handler_name {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                format!(
                    "command invocation name {} does not match handler {handler_name}",
                    input.command_name
                ),
            ));
        }
        Ok((input, cursor))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandWireInput {
    command_name: String,
    argument: String,
    working_dir: String,
    session_id: String,
    model: ModelSelection,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandCompletionWireInput {
    command_name: String,
    argument: String,
    working_dir: String,
    session_id: String,
    model: ModelSelection,
    cursor: usize,
}

fn ensure_not_cancelled(
    cancellation: &InvocationCancellation,
    kind: &str,
) -> Result<(), ErrorPayload> {
    if cancellation.is_cancelled() {
        return Err(ErrorPayload::new(
            WireErrorCode::Cancelled,
            format!("{kind} invocation cancelled"),
        ));
    }
    Ok(())
}

fn require_non_empty(value: &str, handler_kind: &str, field: &str) -> Result<(), ErrorPayload> {
    if value.is_empty() {
        return Err(ErrorPayload::new(
            WireErrorCode::ContextUnavailable,
            format!("worker {handler_kind} call requires {field}"),
        ));
    }
    Ok(())
}

fn parse_json<T: DeserializeOwned>(label: &str, value: Value) -> Result<T, ErrorPayload> {
    serde_json::from_value(value).map_err(|error| {
        ErrorPayload::new(
            WireErrorCode::InvalidInput,
            format!("invalid {label}: {error}"),
        )
    })
}

fn share_messages(
    messages: Vec<astrcode_extension_sdk::llm::LlmMessage>,
) -> Vec<Arc<astrcode_extension_sdk::llm::LlmMessage>> {
    messages.into_iter().map(Arc::new).collect()
}

fn hook_call_ctx(
    session_id: &str,
    working_dir: &str,
    model: ModelSelection,
) -> Result<RuntimeHookCallContext, ErrorPayload> {
    require_non_empty(session_id, "hook", "session_id")?;
    require_non_empty(working_dir, "hook", "working_dir")?;
    Ok(RuntimeHookCallContext::new(
        session_id,
        working_dir,
        model,
        None,
    ))
}

fn pre_tool_use_runtime_ctx(
    input: ToolUseHookInput,
) -> Result<astrcode_extension_sdk::extension::internal::RuntimePreToolUseContext, ErrorPayload> {
    let call = hook_call_ctx(&input.session_id, &input.working_dir, input.model)?;
    let planned_resources = input
        .planned_resources
        .into_iter()
        .map(Into::into)
        .collect();
    Ok(HookInput::new(
        call,
        PreToolUsePayload::new(
            ToolCallId::new(input.tool_call_id),
            input.tool_name,
            input.tool_input,
            input.approval_mode.unwrap_or(ApprovalMode::Manual),
            input.available_tools,
        )
        .with_planned_resources(planned_resources),
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };

    use astrcode_extension_sdk::{
        builder::{command, command_handler, http_handler, manifest, tool, tool_handler},
        extension::{
            ExtensionCapability, ExtensionCommandResult, ExtensionConfigUpdate, ExtensionError,
            ExtensionHttpMethod, ExtensionHttpResponse, ExtensionHttpRoute, ExtensionStartContext,
            ExtensionStopContext, PreToolUseContext, PreToolUseHandler, PreToolUseResult,
            Registrar,
        },
        tool::{ToolPlan, ToolResult},
    };
    use astrcode_s5r_runtime::{
        HostInitialization, InvocationResponse, Peer as HostPeer, PeerInvokeHandler,
        wire::{
            BufferedFrameTransport, FeatureName, PeerInfo,
            protocol::{
                CAP_CONFIG_UPDATE, CAP_CONFIG_VIEW, CAP_HANDLER_INVOKE, CAP_RUNTIME_PING,
                ErrorPayload,
            },
        },
    };
    use serde_json::json;

    use super::*;

    type DuplexTransport = BufferedFrameTransport<
        tokio::io::ReadHalf<tokio::io::DuplexStream>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    >;

    fn duplex_transport_pair() -> (DuplexTransport, DuplexTransport) {
        let (left, right) = tokio::io::duplex(64 * 1024);
        let (lr, lw) = tokio::io::split(left);
        let (rr, rw) = tokio::io::split(right);
        (
            BufferedFrameTransport::from_io(lr, lw),
            BufferedFrameTransport::from_io(rr, rw),
        )
    }

    #[derive(Default)]
    struct MockHostHandler {
        parents: Mutex<Vec<Option<String>>>,
        root_state_done: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl PeerInvokeHandler for MockHostHandler {
        async fn invoke(
            &self,
            invocation: InboundInvoke,
        ) -> Result<InvocationResponse, ErrorPayload> {
            self.parents
                .lock()
                .unwrap()
                .push(invocation.request.parent_invoke_id.clone());
            match invocation.request.operation.as_str() {
                "astrcode.session.root.state" => {
                    self.root_state_done.notify_one();
                    Ok(InvocationResponse::Unary(json!({
                        "lifecycle": "active",
                        "phase": "idle",
                        "active_turn_id": null,
                        "queued_inputs": 0,
                        "message_count": 0
                    })))
                },
                other => Err(ErrorPayload::new(
                    WireErrorCode::UnknownCapability,
                    format!("unexpected host op {other}"),
                )),
            }
        }
    }

    struct FullTestExtension {
        stopped: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl PreToolUseHandler for FullTestExtension {
        async fn handle(&self, ctx: PreToolUseContext) -> Result<PreToolUseResult, ExtensionError> {
            if ctx.tool_name() == "bash" {
                Ok(PreToolUseResult::Block {
                    reason: "blocked bash".into(),
                })
            } else {
                Ok(PreToolUseResult::Allow)
            }
        }
    }

    #[async_trait::async_trait]
    impl Extension for FullTestExtension {
        fn manifest(&self) -> astrcode_extension_sdk::extension::ExtensionManifest {
            manifest("full-ext")
                .version("0.1.0")
                .capability(ExtensionCapability::InputDelivery)
                .capability(ExtensionCapability::PublicHttp)
                .capability(ExtensionCapability::ToolIntercept)
                .build()
        }

        fn register(&self, registrar: &mut Registrar) {
            registrar.tool(
                tool("echo").description("Echo").build(),
                tool_handler(
                    |ctx| async move {
                        assert_eq!(ctx.session_id().as_str(), "sess-1");
                        Ok(ToolPlan::default())
                    },
                    |ctx| async move {
                        let args: Value = ctx.arguments()?;
                        Ok(ToolResult::success(format!(
                            "echo:{}",
                            args["msg"].as_str().unwrap_or("")
                        )))
                    },
                ),
            );
            registrar.command(
                command("hi").description("Say hi").build(),
                command_handler(|ctx| async move {
                    Ok(ExtensionCommandResult::handled(format!(
                        "hi {}",
                        ctx.argument()
                    )))
                }),
            );
            registrar.http_route(
                ExtensionHttpRoute::public(ExtensionHttpMethod::Get, "/ping"),
                http_handler(|_ctx| async move {
                    Ok(ExtensionHttpResponse::json(200, json!({ "pong": true })))
                }),
            );
            registrar.on_pre_tool_use(
                0,
                Arc::new(FullTestExtension {
                    stopped: Arc::clone(&self.stopped),
                }),
            );
        }

        async fn start(&self, ctx: ExtensionStartContext) -> Result<(), ExtensionError> {
            use astrcode_extension_sdk::{
                extension::ExtensionCall, wire::session::HostSessionTargetRequest,
            };
            let host = ctx.host().clone();
            ctx.tasks().spawn("bg-root-state", async move {
                let _ = host
                    .session_control()
                    .unwrap()
                    .root_state(HostSessionTargetRequest {
                        target_session_id: "root-1".into(),
                    })
                    .await
                    .unwrap();
            });
            Ok(())
        }

        async fn stop(&self, _ctx: ExtensionStopContext) -> Result<(), ExtensionError> {
            self.stopped.store(true, Ordering::SeqCst);
            Ok(())
        }

        async fn config_view(&self, raw: &Value, enabled: bool) -> Option<Value> {
            Some(json!({ "enabled": enabled, "raw": raw }))
        }

        async fn apply_config_update(
            &self,
            current: &mut Value,
            patch: &Value,
            currently_enabled: bool,
        ) -> Option<Result<ExtensionConfigUpdate, ExtensionError>> {
            *current = patch.clone();
            Some(Ok(ExtensionConfigUpdate {
                enabled: Some(!currently_enabled),
                warning: Some("updated".into()),
            }))
        }
    }

    #[tokio::test]
    async fn run_transport_drives_full_sdk_extension_lifecycle_and_handlers() {
        let (host_transport, worker_transport) = duplex_transport_pair();
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_task = tokio::spawn(run_transport(
            worker_transport,
            FullTestExtension {
                stopped: Arc::clone(&stopped),
            },
        ));

        let features = BTreeSet::from([
            FeatureName::nested_invoke_v1(),
            FeatureName::model_stream_v1(),
            FeatureName::config_api_v1(),
        ]);
        let mut init = HostInitialization::new("init-1", "full-ext");
        init.supported_features = features.clone();
        init.required_features = BTreeSet::from([FeatureName::nested_invoke_v1()]);
        init.host_operations = vec!["astrcode.session.root.state".into()];

        let host_peer = HostPeer::new(
            host_transport,
            PeerInfo {
                name: "host".into(),
                version: Some("1".into()),
            },
        );
        let (host_peer, _worker_info, manifest) = host_peer.initialize(init).await.unwrap();
        assert_eq!(manifest.tools[0].name, "echo");
        assert_eq!(manifest.commands[0].name, "hi");
        assert_eq!(manifest.http_routes.len(), 1);
        assert_eq!(manifest.hooks.len(), 1);

        let host_peer = host_peer.activate("act-1", Value::Null).await.unwrap();
        let (host_handle, host_driver) = host_peer.into_runtime();
        let host_handler = Arc::new(MockHostHandler::default());
        let host_driver_task = tokio::spawn(host_driver.run(Arc::clone(&host_handler)));

        // Background task launched during `Extension::start` must fire root_state with
        // parent_invoke_id == None.
        tokio::time::timeout(
            Duration::from_secs(2),
            host_handler.root_state_done.notified(),
        )
        .await
        .unwrap();
        assert_eq!(host_handler.parents.lock().unwrap().as_slice(), &[None]);

        assert_eq!(
            host_handle
                .invoke(CAP_RUNTIME_PING, Value::Null)
                .await
                .unwrap(),
            json!({ "ok": true })
        );

        let plan_res: HandlerResult = serde_json::from_value(
            host_handle
                .invoke(
                    CAP_HANDLER_INVOKE,
                    json!({
                        "handler_id": "full-ext:tool:echo",
                        "event": {
                            "phase": "plan",
                            "arguments": { "msg": "hi" },
                            "scope": { "session_id": "sess-1", "working_dir": "/ws" }
                        }
                    }),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(plan_res.effect, HandlerEffect::ToolPlan);

        let exec_res: HandlerResult = serde_json::from_value(
            host_handle
                .invoke(
                    CAP_HANDLER_INVOKE,
                    json!({
                        "handler_id": "full-ext:tool:echo",
                        "event": {
                            "phase": "execute",
                            "arguments": { "msg": "hi" },
                            "scope": { "session_id": "sess-1", "working_dir": "/ws" }
                        }
                    }),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(exec_res.effect, HandlerEffect::ToolOutcome);
        assert_eq!(exec_res.data["content"], "echo:hi");

        let cmd_res: HandlerResult = serde_json::from_value(
            host_handle
                .invoke(
                    CAP_HANDLER_INVOKE,
                    json!({
                        "handler_id": "full-ext:command:hi",
                        "event": {
                            "on": "command",
                            "name": "hi",
                            "input": {
                                "command_name": "hi",
                                "argument": "world",
                                "working_dir": "/ws",
                                "session_id": "sess-1",
                                "model": { "profile_name": "p", "model": "m", "provider_kind": "openai" }
                            }
                        }
                    }),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cmd_res.effect, HandlerEffect::Ok);
        assert_eq!(cmd_res.data["message"], "hi world");

        let hook_res: HandlerResult = serde_json::from_value(
            host_handle
                .invoke(
                    CAP_HANDLER_INVOKE,
                    json!({
                        "handler_id": "full-ext:hook:pre_tool_use",
                        "event": {
                            "on": "pre_tool_use",
                            "input": {
                                "session_id": "sess-1",
                                "working_dir": "/ws",
                                "model": { "profile_name": "p", "model": "m", "provider_kind": "openai" },
                                "tool_call_id": "c-1",
                                "tool_name": "bash",
                                "tool_input": {},
                                "available_tools": []
                            }
                        }
                    }),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(hook_res.effect, HandlerEffect::Block);

        let cfg_view = host_handle
            .invoke(
                CAP_CONFIG_VIEW,
                json!({ "raw": { "k": 1 }, "enabled": true }),
            )
            .await
            .unwrap();
        assert_eq!(
            cfg_view["view"],
            json!({ "enabled": true, "raw": { "k": 1 } })
        );

        let cfg_upd = host_handle
            .invoke(
                CAP_CONFIG_UPDATE,
                json!({ "current": {}, "patch": { "k": 2 }, "currently_enabled": true }),
            )
            .await
            .unwrap();
        assert_eq!(cfg_upd["updated"], json!({ "k": 2 }));
        assert_eq!(cfg_upd["enabled"], false);
        assert_eq!(cfg_upd["warning"], "updated");

        drop(host_handle);
        host_driver_task.abort();
        worker_task.await.unwrap().unwrap();
        assert!(stopped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_transport_reports_mid_frame_truncation_as_error() {
        use tokio::io::AsyncWriteExt;

        let (left, right) = tokio::io::duplex(64 * 1024);
        let (host_read, host_write) = tokio::io::split(left);
        let (worker_read, worker_write) = tokio::io::split(right);
        let raw_host_write = Arc::new(tokio::sync::Mutex::new(host_write));

        struct SharedWriter(Arc<tokio::sync::Mutex<tokio::io::WriteHalf<tokio::io::DuplexStream>>>);

        impl tokio::io::AsyncWrite for SharedWriter {
            fn poll_write(
                self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
                buf: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                let Ok(mut guard) = self.0.try_lock() else {
                    cx.waker().wake_by_ref();
                    return std::task::Poll::Pending;
                };
                std::pin::Pin::new(&mut *guard).poll_write(cx, buf)
            }

            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                let Ok(mut guard) = self.0.try_lock() else {
                    cx.waker().wake_by_ref();
                    return std::task::Poll::Pending;
                };
                std::pin::Pin::new(&mut *guard).poll_flush(cx)
            }

            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                let Ok(mut guard) = self.0.try_lock() else {
                    cx.waker().wake_by_ref();
                    return std::task::Poll::Pending;
                };
                std::pin::Pin::new(&mut *guard).poll_shutdown(cx)
            }
        }

        struct MinimalExt;

        impl Extension for MinimalExt {
            fn manifest(&self) -> astrcode_extension_sdk::extension::ExtensionManifest {
                manifest("minimal-ext").version("0.1.0").build()
            }
        }

        let worker_transport = BufferedFrameTransport::from_io(worker_read, worker_write);
        let worker_task = tokio::spawn(run_transport(worker_transport, MinimalExt));

        let host_transport =
            BufferedFrameTransport::from_io(host_read, SharedWriter(Arc::clone(&raw_host_write)));
        let host_peer = HostPeer::new(
            host_transport,
            PeerInfo {
                name: "host".into(),
                version: Some("1".into()),
            },
        );
        let (host_peer, _, _) = host_peer
            .initialize(HostInitialization::new("init-trunc", "minimal-ext"))
            .await
            .unwrap();
        let host_peer = host_peer.activate("act-trunc", Value::Null).await.unwrap();
        drop(host_peer);

        // Write a truncated frame header+partial payload and immediately close the stream.
        {
            let mut writer = raw_host_write.lock().await;
            writer.write_all(b"32\n{\"partial\"").await.unwrap();
            writer.flush().await.unwrap();
            writer.shutdown().await.unwrap();
        }
        drop(raw_host_write);

        let result = worker_task.await.unwrap();
        assert!(
            result.is_err(),
            "mid-frame truncation must fail run_transport instead of exiting cleanly"
        );
    }

    #[test]
    fn command_wire_inputs_are_strict() {
        let cmd: CommandWireEvent = serde_json::from_value(json!({
            "on": "command",
            "input": {
                "command_name": "hi",
                "argument": "world",
                "working_dir": "/ws",
                "session_id": "s-1",
                "model": { "profile_name": "p", "model": "m", "provider_kind": "openai" }
            }
        }))
        .unwrap();
        let (cmd_input, cursor) = cmd.into_parts("hi").unwrap();
        assert_eq!(cmd_input.command_name, "hi");
        assert_eq!(cursor, None);

        let named_cmd: CommandWireEvent = serde_json::from_value(json!({
            "on": "command",
            "name": "demo",
            "input": {
                "command_name": "demo",
                "argument": "arg",
                "working_dir": "/ws",
                "session_id": "s-1",
                "model": { "profile_name": "p", "model": "m", "provider_kind": "openai" }
            }
        }))
        .unwrap();
        let (named_input, cursor) = named_cmd.into_parts("demo").unwrap();
        assert_eq!(named_input.command_name, "demo");
        assert_eq!(cursor, None);

        let complete: CommandWireEvent = serde_json::from_value(json!({
            "on": "command_complete",
            "name": "demo",
            "input": {
                "command_name": "demo",
                "argument": "wo",
                "cursor": 2,
                "working_dir": "/ws",
                "session_id": "s-1",
                "model": { "profile_name": "p", "model": "m", "provider_kind": "openai" }
            }
        }))
        .unwrap();
        let (complete_input, cursor) = complete.into_parts("demo").unwrap();
        assert_eq!(complete_input.argument, "wo");
        assert_eq!(cursor, Some(2));

        let mismatched_event_name: CommandWireEvent = serde_json::from_value(json!({
            "on": "command",
            "name": "other",
            "input": {
                "command_name": "demo",
                "argument": "arg",
                "working_dir": "/ws",
                "session_id": "s-1",
                "model": { "profile_name": "p", "model": "m", "provider_kind": "openai" }
            }
        }))
        .unwrap();
        let err = mismatched_event_name.into_parts("demo").unwrap_err();
        assert_eq!(err.code_enum(), Some(WireErrorCode::InvalidInput));

        let mismatched_handler_name: CommandWireEvent = serde_json::from_value(json!({
            "on": "command_complete",
            "name": "demo",
            "input": {
                "command_name": "demo",
                "argument": "wo",
                "cursor": 2,
                "working_dir": "/ws",
                "session_id": "s-1",
                "model": { "profile_name": "p", "model": "m", "provider_kind": "openai" }
            }
        }))
        .unwrap();
        let err = mismatched_handler_name.into_parts("other").unwrap_err();
        assert_eq!(err.code_enum(), Some(WireErrorCode::InvalidInput));

        assert!(
            serde_json::from_value::<CommandWireEvent>(json!({
                "on": "command",
                "input": {
                    "command_name": "hi",
                    "argument": "world",
                    "working_dir": "/ws",
                    "session_id": "s-1",
                    "model": { "profile_name": "p", "model": "m", "provider_kind": "openai" },
                    "unexpected": true
                }
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<CommandWireEvent>(json!({
                "on": "command_complete",
                "input": {
                    "command_name": "hi",
                    "argument": "wo",
                    "cursor": 2,
                    "working_dir": "/ws",
                    "session_id": "s-1",
                    "model": { "profile_name": "p", "model": "m", "provider_kind": "openai" },
                    "unexpected": true
                }
            }))
            .is_err()
        );
    }
}
