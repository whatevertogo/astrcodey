//! Host-only construction and mutation seam for author-facing extension contexts.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use astrcode_core::event::{EventDeliveryReceipt, EventSendError};
pub use astrcode_core::{
    hooks::{
        HookInput, RuntimeContinueAfterStopContext, RuntimeHookCallContext,
        RuntimeLifecycleContext, RuntimePostCompactContext, RuntimePostToolUseContext,
        RuntimePreCompactContext, RuntimePreToolUseContext, RuntimePromptBuildContext,
        RuntimeProviderContext, RuntimeProviderRequestErrorContext,
        RuntimeProviderSettlementContext, RuntimeUserMessageEnvelopeContext,
        append_provider_messages, append_user_message_text, narrow_provider_tools,
        replace_post_tool_result, replace_pre_tool_input, replace_provider_messages,
        replace_provider_tools, replace_user_message_text, runtime_continue_after_stop_context,
        runtime_lifecycle_context, runtime_lifecycle_for_step_start, runtime_post_compact_context,
        runtime_post_tool_use_context, runtime_pre_compact_context, runtime_pre_tool_use_context,
        runtime_prompt_build_context, runtime_provider_context,
        runtime_provider_request_error_context, runtime_provider_settlement_context,
        runtime_user_message_envelope_context, set_provider_max_output_tokens,
    },
    types::{EventId, SessionId},
};
use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

pub use super::registration_validation::{
    canonical_registration_name, canonicalize_command_name, custom_event_subscription_matches,
    extension_http_route_patterns_conflict, fixed_hook_mode, has_duplicate_registration_name,
    hook_mode_is_supported, match_extension_http_route, normalize_custom_event_subscription,
    validate_custom_event_subscription, validate_extension_http_route,
};
use super::{
    CommandCompletionContext, CommandContext, CommandDiscoveryContext, CustomEventContext,
    CustomEventDeclaration, CustomEventDelivery, CustomEventEmitter, ExtensionCallContext,
    ExtensionConfig, ExtensionHttpRequest, ExtensionHttpRoute, ExtensionPaths,
    ExtensionStartContext, ExtensionStopContext, ExtensionTasks, HookContext, HttpContext,
    ProviderContributionId, ProviderSettlementPayload, StopReason, ToolContext,
    ToolDiscoveryContext, ToolPlanContext,
};
use crate::{config::ModelSelection, host::ExtensionHost, tool::ToolDefinition};

/// Host-bound event ingress. Extension authors emit through [`CustomEventEmitter`].
#[async_trait]
pub trait CustomEventSink: Send + Sync {
    async fn emit(
        &self,
        event_type: &str,
        schema_version: u32,
        delivery: CustomEventDelivery,
        payload: serde_json::Value,
    ) -> Result<EventDeliveryReceipt, EventSendError>;

    fn try_emit(
        &self,
        event_type: &str,
        schema_version: u32,
        delivery: CustomEventDelivery,
        payload: serde_json::Value,
    ) -> Result<(), EventSendError>;
}

pub fn extension_paths(
    extension_id: &str,
    global_store_dir: Option<&Path>,
    session_store_dir: Option<&Path>,
) -> ExtensionPaths {
    ExtensionPaths::from_runtime(extension_id, global_store_dir, session_store_dir)
}

pub fn extension_config(
    extension_id: impl Into<String>,
    value: serde_json::Value,
) -> ExtensionConfig {
    ExtensionConfig::from_runtime(extension_id, value)
}

pub fn extension_config_value(config: &ExtensionConfig) -> &serde_json::Value {
    config.value()
}

pub const fn extension_stop_context(reason: StopReason) -> ExtensionStopContext {
    ExtensionStopContext::from_runtime(reason)
}

pub fn extension_tasks(extension_id: impl Into<String>) -> ExtensionTasks {
    ExtensionTasks::new(extension_id)
}

pub fn suspended_extension_tasks(extension_id: impl Into<String>) -> ExtensionTasks {
    ExtensionTasks::new_suspended(extension_id)
}

pub fn activate_extension_tasks(tasks: &ExtensionTasks) {
    tasks.activate();
}

pub fn cancel_extension_tasks(tasks: &ExtensionTasks) {
    tasks.cancel();
}

pub async fn wait_extension_tasks(tasks: &ExtensionTasks, timeout: Duration) -> bool {
    tasks.wait(timeout).await
}

pub fn extension_call_context(
    extension_id: impl Into<String>,
    paths: ExtensionPaths,
    host: ExtensionHost,
    events: CustomEventEmitter,
    cancellation: CancellationToken,
) -> ExtensionCallContext {
    ExtensionCallContext::from_runtime(extension_id, paths, host, events, cancellation)
}

pub fn retain_call_cancellation(context: ExtensionCallContext) -> ExtensionCallContext {
    context.retain_cancellation_after_context_drop()
}

pub fn extension_start_context(
    call: ExtensionCallContext,
    tasks: ExtensionTasks,
    config: ExtensionConfig,
    startup_working_dir: Option<PathBuf>,
) -> ExtensionStartContext {
    ExtensionStartContext::from_runtime(call, tasks, config, startup_working_dir)
}

pub fn custom_event_emitter(
    declarations: impl IntoIterator<Item = CustomEventDeclaration>,
    sink: Option<Arc<dyn CustomEventSink>>,
) -> CustomEventEmitter {
    CustomEventEmitter::from_runtime(declarations, sink)
}

#[allow(clippy::too_many_arguments)]
pub fn custom_event_context(
    call: ExtensionCallContext,
    session_id: SessionId,
    turn_id: Option<String>,
    event_id: EventId,
    seq: Option<u64>,
    source_extension_id: String,
    event_type: String,
    schema_version: u32,
    causation_id: Option<EventId>,
    cascade_depth: u8,
    payload: serde_json::Value,
) -> CustomEventContext {
    CustomEventContext::from_runtime(
        call,
        session_id,
        turn_id,
        event_id,
        seq,
        source_extension_id,
        event_type,
        schema_version,
        causation_id,
        cascade_depth,
        payload,
    )
}

pub fn http_context(
    call: ExtensionCallContext,
    route: ExtensionHttpRoute,
    request: ExtensionHttpRequest,
    caller_extension_id: Option<String>,
) -> HttpContext {
    HttpContext::from_runtime(call, route, request, caller_extension_id)
}

pub fn author_hook_context<P>(call: ExtensionCallContext, input: &HookInput<P>) -> HookContext<P>
where
    P: Clone,
{
    HookContext::from_runtime(call, input)
}

pub fn author_provider_settlement_context(
    call: ExtensionCallContext,
    runtime: &RuntimeProviderSettlementContext,
    contribution_id: ProviderContributionId,
) -> super::ProviderSettlementContext {
    let input = HookInput::new(
        runtime.call().clone(),
        ProviderSettlementPayload::new(runtime.request_id().clone(), contribution_id),
    );
    HookContext::from_runtime(call, &input)
}

pub fn tool_discovery_context(
    call: ExtensionCallContext,
    working_dir: impl Into<PathBuf>,
    generation: u64,
) -> ToolDiscoveryContext {
    ToolDiscoveryContext::from_runtime(call, working_dir, generation)
}

pub fn command_discovery_context(
    call: ExtensionCallContext,
    working_dir: impl Into<PathBuf>,
    generation: u64,
) -> CommandDiscoveryContext {
    CommandDiscoveryContext::from_runtime(call, working_dir, generation)
}

pub fn command_context(
    call: ExtensionCallContext,
    session_id: SessionId,
    turn_id: Option<String>,
    working_dir: PathBuf,
    model: ModelSelection,
    command_name: impl Into<String>,
    argument: impl Into<String>,
) -> CommandContext {
    CommandContext::from_runtime(
        super::SessionCallContext::from_runtime(call, session_id, turn_id),
        working_dir,
        model,
        command_name,
        argument,
    )
}

pub fn command_completion_context(
    command: CommandContext,
    cursor: usize,
) -> CommandCompletionContext {
    CommandCompletionContext::for_runtime(command, cursor)
}

#[allow(clippy::too_many_arguments)]
pub fn tool_context(
    call: ExtensionCallContext,
    session_id: SessionId,
    turn_id: Option<String>,
    working_dir: PathBuf,
    tool_name: impl Into<String>,
    call_id: Option<String>,
    arguments: serde_json::Value,
    model_id: Option<String>,
    available_tools: impl Into<std::sync::Arc<[ToolDefinition]>>,
) -> ToolContext {
    ToolContext::from_runtime(
        super::SessionCallContext::from_runtime(call, session_id, turn_id),
        working_dir,
        tool_name,
        call_id,
        arguments,
        model_id,
        available_tools,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn tool_plan_context(
    extension_id: impl Into<String>,
    session_id: SessionId,
    turn_id: Option<String>,
    working_dir: PathBuf,
    tool_name: impl Into<String>,
    call_id: Option<String>,
    arguments: serde_json::Value,
    cancellation: CancellationToken,
) -> ToolPlanContext {
    ToolPlanContext::from_runtime(
        extension_id,
        session_id,
        working_dir,
        tool_name,
        arguments,
        cancellation,
    )
    .with_turn_id(turn_id)
    .with_call_id(call_id)
}

/// Constructs a service call after the host has resolved and authorized its binding.
pub fn service_context(
    call: super::ExtensionCallContext,
    caller: String,
    working_dir: Option<std::path::PathBuf>,
    session_id: Option<String>,
) -> super::ServiceContext {
    super::ServiceContext::from_runtime(call, caller, working_dir, session_id)
}
