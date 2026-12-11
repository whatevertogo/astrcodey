//! Host-side runtime for disk extensions.
//!
//! A disk extension ships as an executable that speaks the S5R 3.0 subprocess
//! protocol (stdio, decimal-length-prefixed JSON frames). This module owns the
//! host half of that protocol: process supervision, the peer session state
//! machine, and the adapter that presents the remote extension as the same
//! in-process [`Extension`] contracts bundled extensions implement.
//!
//! See `astrcode-s5r-runtime::s5r` for the shared protocol types and
//! `docs/s5r-protocol.md` for the wire protocol specification.

mod session_support;
mod v3_session;

use std::{path::Path, sync::Arc, time::Duration};

use astrcode_extension_sdk::{
    builder::manifest,
    extension::{
        AfterProviderResponseHandler, BeforeProviderRequestHandler, CommandCompletionContext,
        CommandCompletions, CommandContext, CommandHandler, ContinueAfterStopContext,
        ContinueAfterStopHandler, ContinueAfterStopResult, CustomEventContext,
        CustomEventDisposition, CustomEventHandler, Extension, ExtensionCall, ExtensionCallContext,
        ExtensionCommandResult, ExtensionConfigUpdate, ExtensionError, ExtensionHttpHandler,
        ExtensionHttpResponse, ExtensionPackageManifest, ExtensionStartContext,
        ExtensionStopContext, HookResult, HttpContext, LifecycleContext, LifecycleEvent,
        LifecycleHandler, PostCompactContext, PostCompactHandler, PostToolUseContext,
        PostToolUseHandler, PostToolUseResult, PreCompactContext, PreCompactHandler,
        PreCompactResult, PreToolUseContext, PreToolUseHandler, PreToolUseResult,
        PreparedProviderContribution, PromptBuildContext, PromptBuildHandler, PromptContributions,
        ProviderContext, ProviderContributionHandler, ProviderRequestEffect,
        ProviderRequestErrorContext, ProviderRequestErrorEffect, ProviderRequestErrorHandler,
        ProviderSettlementContext, Registrar, SlashCommand, ToolContext, ToolHandler,
        ToolInputTransformHandler, ToolInputTransformResult, ToolPlanContext,
        UserMessageEnvelopeContext, UserMessageEnvelopeHandler, UserMessageEnvelopeResult,
        internal::extension_config_value,
    },
    tool::{ExecutionMode, ToolPlan},
};
use astrcode_s5r_runtime::{
    s5r::{
        ResourceAccessDto, ToolInvocationPhase, ToolInvocationRequest, ToolInvocationScope,
        ToolPlanDto,
        hooks::{
            CandidateModelDto, ContinueAfterStopHookInput, ExchangeSummaryDto, LifecycleHookInput,
            MessageAttachmentDto, PostCompactHookInput, PostToolUseHookInput, PreCompactHookInput,
            PromptBuildHookInput, ProviderContributionHookInput, ProviderHookInput,
            ProviderRequestErrorHookInput, ToolUseHookInput, UserMessageEnvelopeHookInput,
            decode_after_provider_response_result, decode_post_compact_result,
            provider_contribution_from_wire, provider_request_effect_requires_rewrite_feature,
        },
    },
    wire::{HandlerEffect, HandlerId, HandlerKind, HandlerResult, ToolOutcome},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::{
    extension_manifest::{HookSubscriptionKind, ToolHookEvent},
    host_router::{HostRouter, InvokeContext},
    s5r_ext::v3_session::S5rV3Session as S5rSession,
};

pub struct S5rExtension {
    session: Arc<S5rSession>,
}

const DEFAULT_INVOKE_TIMEOUT: Duration = Duration::from_secs(120);

impl S5rExtension {
    pub async fn load(
        ext_dir: &Path,
        manifest: &ExtensionPackageManifest,
        host_router: Arc<HostRouter>,
    ) -> Result<Arc<Self>, String> {
        let (program, args) = parse_command(manifest, ext_dir)?;
        let env = parse_env(manifest);
        let session = S5rSession::spawn(
            &program,
            &args,
            ext_dir,
            &env,
            &manifest.extension_id,
            host_router,
        )
        .await?;
        Ok(Arc::new(Self { session }))
    }
}

pub(crate) fn parse_command(
    manifest: &ExtensionPackageManifest,
    ext_dir: &Path,
) -> Result<(String, Vec<String>), String> {
    if manifest.command.is_empty() {
        return Err("'command' must contain at least the executable path".into());
    }
    let program = manifest.command[0].clone();
    if program.trim().is_empty() {
        return Err("'command[0]' must not be empty".into());
    }
    let program_path = Path::new(&program);
    if program_path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
        || program.split(['/', '\\']).any(|segment| segment == "..")
    {
        return Err(format!(
            "'command[0]' must not contain parent-directory traversal ('..'): {program}"
        ));
    }
    let program = if program_path.is_absolute() {
        program
    } else if program.contains('/') || program.contains('\\') {
        ext_dir.join(program_path).to_string_lossy().into_owned()
    } else {
        program
    };
    let args = manifest.command[1..].to_vec();
    Ok((program, args))
}

fn parse_env(manifest: &ExtensionPackageManifest) -> Vec<(String, String)> {
    manifest
        .env
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

#[async_trait::async_trait]
impl Extension for S5rExtension {
    fn runtime_failure(&self) -> Option<tokio::sync::watch::Receiver<Option<String>>> {
        Some(self.session.runtime_failure())
    }

    fn uses_external_transport(&self) -> bool {
        true
    }
    fn manifest(&self) -> astrcode_extension_sdk::extension::ExtensionManifest {
        let registration = self.session.registration();
        let builder = registration.capabilities.iter().copied().fold(
            manifest(&registration.extension_id)
                .version(&registration.version)
                .description("External S5R extension"),
            |builder, capability| builder.capability(capability),
        );
        let builder = registration
            .service_dependencies
            .iter()
            .fold(builder, |builder, d| {
                builder.dependency(d.service.clone(), d.kind)
            });
        let builder = registration
            .service_permissions
            .iter()
            .fold(builder, |builder, key| builder.allow_service(key.clone()));
        registration
            .required_transport_features
            .iter()
            .copied()
            .fold(builder, |builder, feature| {
                builder.requires_transport(feature)
            })
            .build()
    }

    fn register(&self, reg: &mut Registrar) {
        let registration = self.session.registration();
        for key in &registration.services {
            reg.service(
                key.clone(),
                Arc::new(S5rServiceHandler {
                    session: self.session.clone(),
                    key: key.clone(),
                }),
            );
        }
        for decl in &registration.custom_events {
            reg.declare_custom_event(decl.clone());
        }
        for subscription in &registration.custom_event_subscriptions {
            reg.on_custom_event(
                subscription.clone(),
                0,
                Arc::new(S5rCustomEventHandler {
                    session: Arc::clone(&self.session),
                    ext_id: registration.extension_id.clone(),
                    subscription_id: subscription.id.clone(),
                }),
            );
        }
        for tool_def in &registration.tools {
            let mut execution_policy = tool_def.execution_policy();
            execution_policy.timeout = execution_policy.timeout.or(Some(DEFAULT_INVOKE_TIMEOUT));
            reg.tool(
                tool_def.clone().with_execution_policy(execution_policy),
                Arc::new(S5rToolHandler {
                    session: Arc::clone(&self.session),
                    extension_id: registration.extension_id.clone(),
                    execution_mode: execution_policy.mode,
                }),
            );
        }
        for cmd in &registration.commands {
            reg.command(
                cmd.clone(),
                Arc::new(S5rCommandHandler {
                    session: Arc::clone(&self.session),
                    extension_id: registration.extension_id.clone(),
                    command: cmd.clone(),
                }),
            );
        }
        for entry in &registration.http_routes {
            reg.http_route(
                entry.route.clone(),
                Arc::new(S5rHttpHandler {
                    session: Arc::clone(&self.session),
                    handler_id: entry.handler_id.clone(),
                }),
            );
        }
        for view in &registration.workbench_views {
            reg.workbench_view(view.clone());
        }
        for subscription in &registration.subscriptions {
            let priority = subscription.priority;
            let handler = Arc::new(S5rHookHandler {
                session: Arc::clone(&self.session),
                ext_id: registration.extension_id.clone(),
                on: subscription.event_name().into(),
            });
            match &subscription.kind {
                HookSubscriptionKind::Compact { event } => match event {
                    astrcode_extension_sdk::extension::CompactEvent::PreCompact => {
                        reg.on_pre_compact(priority, handler);
                    },
                    astrcode_extension_sdk::extension::CompactEvent::PostCompact => {
                        reg.on_post_compact(priority, handler);
                    },
                },
                HookSubscriptionKind::ToolUse {
                    event,
                    mode,
                    target,
                } => match event {
                    ToolHookEvent::ToolInputTransform => {
                        reg.on_tool_input_transform_for(target.clone(), priority, handler);
                    },
                    ToolHookEvent::PreToolUse => {
                        reg.on_pre_tool_use_for(target.clone(), priority, handler);
                    },
                    ToolHookEvent::PostToolUse => {
                        reg.on_post_tool_use_for(target.clone(), *mode, priority, handler);
                    },
                },
                HookSubscriptionKind::ContinueAfterStop { options } => {
                    reg.on_continue_after_stop(priority, *options, handler);
                },
                HookSubscriptionKind::ProviderRequestError { options } => {
                    reg.on_provider_request_error(priority, *options, handler);
                },
                HookSubscriptionKind::Lifecycle { event, mode } => match event {
                    LifecycleEvent::BeforeProviderRequest => {
                        reg.on_before_provider_request(*mode, priority, handler);
                    },
                    LifecycleEvent::ProviderContribution => {
                        reg.on_provider_contribution(priority, handler);
                    },
                    LifecycleEvent::AfterProviderResponse => {
                        reg.on_after_provider_response(priority, handler);
                    },
                    LifecycleEvent::PromptBuild => {
                        reg.on_prompt_build(priority, handler);
                    },
                    LifecycleEvent::UserMessageEnvelope => {
                        reg.on_user_message_envelope(priority, handler);
                    },
                    other => {
                        reg.on_lifecycle(other.clone(), *mode, priority, handler);
                    },
                },
            }
        }
    }

    async fn start(&self, ctx: ExtensionStartContext) -> Result<(), ExtensionError> {
        let invoke_context =
            crate::runner::transport_invoke_context(ctx.host()).ok_or_else(|| {
                ExtensionError::Internal(
                    "s5r startup requires the runner-provided transport context".to_owned(),
                )
            })?;
        self.session.set_detached_invoke_context(invoke_context);
        self.session
            .activate(extension_config_value(ctx.config()).clone())
            .await
    }

    async fn stop(&self, _ctx: ExtensionStopContext) -> Result<(), ExtensionError> {
        self.session.shutdown().await;
        Ok(())
    }

    async fn health(&self) -> Result<(), ExtensionError> {
        self.session.ping().await
    }

    async fn config_view(&self, raw: &Value, enabled: bool) -> Option<Value> {
        if !self.session.supports_config_api() {
            return None;
        }
        let registration = self.session.registration();
        // Workers that explicitly declare either config hook flag advertise their exact hook
        // surface; workers leaving both false (e.g. Rust trait default-impl workers) probe once
        // until UnknownCapability.
        let should_invoke = if registration.has_config_view || registration.has_config_update {
            registration.has_config_view
        } else {
            self.session.may_support_config_view()
        };
        if !should_invoke {
            return None;
        }
        match self.session.config_view(raw, enabled).await {
            Ok(view) => Some(view),
            Err(ExtensionError::Host(host))
                if host.code_enum()
                    == Some(astrcode_extension_sdk::WireErrorCode::UnknownCapability) =>
            {
                self.session.mark_config_view_unsupported();
                None
            },
            Err(error) => {
                tracing::warn!(
                    extension_id = %self.session.registration().extension_id,
                    %error,
                    "S5R config_view hook failed; falling back to host default view"
                );
                None
            },
        }
    }

    async fn apply_config_update(
        &self,
        current: &mut Value,
        patch: &Value,
        currently_enabled: bool,
    ) -> Option<Result<ExtensionConfigUpdate, ExtensionError>> {
        if !self.session.supports_config_api() {
            return None;
        }
        let registration = self.session.registration();
        let should_invoke = if registration.has_config_view || registration.has_config_update {
            registration.has_config_update
        } else {
            self.session.may_support_config_update()
        };
        if !should_invoke {
            return None;
        }
        match self
            .session
            .apply_config_update(current, patch, currently_enabled)
            .await
        {
            Err(ExtensionError::Host(host))
                if host.code_enum()
                    == Some(astrcode_extension_sdk::WireErrorCode::UnknownCapability) =>
            {
                self.session.mark_config_update_unsupported();
                None
            },
            other => Some(other),
        }
    }
}

struct S5rHttpHandler {
    session: Arc<S5rSession>,
    handler_id: HandlerId,
}

#[async_trait::async_trait]
impl ExtensionHttpHandler for S5rHttpHandler {
    async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        let invoke_ctx = require_transport_invoke_ctx(ctx.call())?;
        let event = serde_json::to_value(ctx.request()).map_err(|error| {
            ExtensionError::Internal(format!("serialize HTTP request: {error}"))
        })?;
        let response = self
            .session
            .invoke_sequential(&self.handler_id, event, &invoke_ctx, DEFAULT_INVOKE_TIMEOUT)
            .await?;
        parse_http_response(&response)
    }
}

fn require_transport_invoke_ctx(
    call: &ExtensionCallContext,
) -> Result<InvokeContext, ExtensionError> {
    crate::runner::transport_invoke_context(call.host()).ok_or_else(|| {
        ExtensionError::Internal(
            "s5r invocation requires the runner-provided transport context".to_owned(),
        )
    })
}

/// Serializes a typed hook input DTO (`astrcode_s5r_runtime::s5r::hooks`) to the wire
/// `input` field. Worker-side typed handlers deserialize the same DTO, so the payload
/// shape has a single source.
fn serialize_hook_input(input: impl serde::Serialize) -> Result<Value, ExtensionError> {
    serde_json::to_value(input)
        .map_err(|error| ExtensionError::Internal(format!("serialize hook input: {error}")))
}

async fn invoke_hook(
    session: &S5rSession,
    extension_id: &str,
    hook_name: &str,
    invoke_context: &InvokeContext,
    input: serde_json::Value,
) -> Result<HandlerResult, ExtensionError> {
    let handler = handler_id(extension_id, HandlerKind::Hook, hook_name)?;
    session
        .invoke_sequential(
            &handler,
            json!({ "on": hook_name, "input": input }),
            invoke_context,
            DEFAULT_INVOKE_TIMEOUT,
        )
        .await
}

fn handler_id(
    extension_id: &str,
    kind: HandlerKind,
    name: &str,
) -> Result<HandlerId, ExtensionError> {
    HandlerId::new(extension_id, kind, name).map_err(ExtensionError::Internal)
}

fn unexpected_effect(handler: &str, effect: HandlerEffect) -> ExtensionError {
    ExtensionError::Internal(format!(
        "unexpected {effect:?} effect from {handler} handler"
    ))
}

fn parse_http_response(resp: &HandlerResult) -> Result<ExtensionHttpResponse, ExtensionError> {
    if resp.effect != HandlerEffect::HttpResponse {
        return Err(ExtensionError::Internal(format!(
            "expected http_response effect, got {:?}",
            resp.effect
        )));
    }
    resp.decode_data()
        .map_err(|error| ExtensionError::Internal(format!("parse HTTP response: {error}")))
}

fn parse_tool_result(
    resp: &HandlerResult,
) -> Result<astrcode_extension_sdk::tool::ToolResult, ExtensionError> {
    match resp.effect {
        HandlerEffect::ToolOutcome => {
            let outcome: ToolOutcome = resp
                .decode_data()
                .map_err(|e| ExtensionError::Internal(format!("parse tool_outcome: {e}")))?;
            Ok(astrcode_extension_sdk::tool::ToolResult::text(
                outcome.content,
                outcome.is_error,
                outcome.metadata,
            ))
        },
        effect => Err(unexpected_effect("tool", effect)),
    }
}

fn parse_ok_data<T: DeserializeOwned>(
    resp: &HandlerResult,
    handler: &str,
    label: &str,
) -> Result<T, ExtensionError> {
    if resp.effect != HandlerEffect::Ok {
        return Err(unexpected_effect(handler, resp.effect));
    }
    resp.decode_data()
        .map_err(|error| ExtensionError::Internal(format!("parse {label}: {error}")))
}

fn parse_before_provider_request_effect(
    resp: &HandlerResult,
    allow_rewrite: bool,
) -> Result<ProviderRequestEffect, ExtensionError> {
    let effect = ProviderRequestEffect::try_from(resp)?;
    if !allow_rewrite && provider_request_effect_requires_rewrite_feature(&effect) {
        tracing::warn!(
            effect = ?resp.effect,
            "s5r before_provider_request returned rewrite effect without negotiated provider_rewrite_v1"
        );
        return Err(ExtensionError::Internal(
            "before_provider_request rewrite effect requires negotiated provider_rewrite_v1".into(),
        ));
    }
    Ok(effect)
}

/// Shared S5R hook adapter implementing every host-side hook trait for one subscribed event.
struct S5rHookHandler {
    session: Arc<S5rSession>,
    ext_id: String,
    on: String,
}

macro_rules! s5r_hook_impl {
    ($trait:ident, $method:ident, $ctx:ty, $output:ty, | $c:ident | $input:expr) => {
        s5r_hook_impl!($trait, $method, $ctx, $output, |$c| $input, |resp| {
            <$output>::try_from(resp)
        });
    };
    (
        $trait:ident,
        $method:ident,
        $ctx:ty,
        $output:ty, |
        $c:ident |
        $input:expr, |
        $r:ident |
        $parse:expr
    ) => {
        s5r_hook_impl!(
            $trait,
            $method,
            $ctx,
            $output,
            |_this, $c| $input,
            |_this, $r| $parse
        );
    };
    (
        $trait:ident,
        $method:ident,
        $ctx:ty,
        $output:ty, |
        $self_in:ident,
        $c:ident |
        $input:expr, |
        $self_out:ident,
        $r:ident |
        $parse:expr
    ) => {
        #[async_trait::async_trait]
        impl $trait for S5rHookHandler {
            async fn $method(&self, $c: $ctx) -> Result<$output, ExtensionError> {
                let invoke_ctx = require_transport_invoke_ctx($c.call())?;
                let input = {
                    let $self_in = self;
                    serialize_hook_input($input)?
                };
                let $r =
                    &invoke_hook(&self.session, &self.ext_id, &self.on, &invoke_ctx, input).await?;
                let $self_out = self;
                $parse
            }
        }
    };
}

struct S5rToolHandler {
    session: Arc<S5rSession>,
    extension_id: String,
    execution_mode: ExecutionMode,
}

fn serialize_tool_invocation(request: ToolInvocationRequest) -> Result<Value, ExtensionError> {
    serde_json::to_value(request)
        .map_err(|error| ExtensionError::Internal(format!("serialize tool invocation: {error}")))
}

#[async_trait::async_trait]
impl ToolHandler for S5rToolHandler {
    async fn plan(&self, ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        let tool_name = ctx.tool_name().to_owned();
        let event = serialize_tool_invocation(ToolInvocationRequest {
            phase: ToolInvocationPhase::Plan,
            arguments: ctx.raw_arguments().clone(),
            scope: ToolInvocationScope {
                session_id: ctx.session_id().to_string(),
                working_dir: ctx.working_dir().to_string_lossy().into_owned(),
                turn_id: ctx.turn_id().map(str::to_owned),
                tool_call_id: ctx.call_id().map(str::to_owned),
            },
        })?;
        let invoke_context = InvokeContext {
            extension_id: self.extension_id.clone(),
            session_id: Some(ctx.session_id().to_string()),
            tool_call_id: ctx.call_id().map(str::to_owned),
            working_dir: Some(ctx.working_dir().to_string_lossy().into_owned()),
            cancel_token: Some(ctx.cancellation().clone()),
            planning: true,
            ..InvokeContext::default()
        };
        let handler = handler_id(&self.extension_id, HandlerKind::Tool, &tool_name)?;
        let response = self
            .session
            .invoke_handler(
                &handler,
                event,
                &invoke_context,
                self.execution_mode,
                Some(DEFAULT_INVOKE_TIMEOUT),
            )
            .await?;
        if response.effect != HandlerEffect::ToolPlan {
            return Err(ExtensionError::Internal(format!(
                "tool planner returned {:?}, expected tool_plan",
                response.effect
            )));
        }
        serde_json::from_value::<ToolPlanDto>(response.data)
            .map(ToolPlan::from)
            .map_err(|error| ExtensionError::Internal(format!("parse tool plan: {error}")))
    }

    async fn execute(
        &self,
        ctx: ToolContext,
    ) -> Result<astrcode_extension_sdk::tool::ToolExecutionResult, ExtensionError> {
        let tool_name = ctx.tool_name().to_owned();
        let arguments = ctx.raw_arguments().clone();
        let session_id = ctx.session_id().to_string();
        let working_dir = ctx.working_dir().to_string_lossy().into_owned();
        let tool_call_id = ctx.call_id().map(str::to_owned);
        let turn_id = ctx.turn_id().map(str::to_owned);
        let invoke_ctx = require_transport_invoke_ctx(ctx.call())?;
        let event = serialize_tool_invocation(ToolInvocationRequest {
            phase: ToolInvocationPhase::Execute,
            arguments,
            scope: ToolInvocationScope {
                session_id,
                working_dir,
                turn_id,
                tool_call_id,
            },
        })?;
        let hid = handler_id(&self.extension_id, HandlerKind::Tool, &tool_name)?;
        let resp = self
            .session
            .invoke_handler(&hid, event, &invoke_ctx, self.execution_mode, None)
            .await?;
        parse_tool_result(&resp).map(Into::into)
    }
}

struct S5rCommandHandler {
    session: Arc<S5rSession>,
    extension_id: String,
    command: SlashCommand,
}

impl S5rCommandHandler {
    async fn invoke_command<T: DeserializeOwned>(
        &self,
        call: &ExtensionCallContext,
        command_name: &str,
        event_name: &str,
        input: Value,
        label: &str,
    ) -> Result<T, ExtensionError> {
        let invoke_ctx = require_transport_invoke_ctx(call)?;
        let event = json!({
            "on": event_name,
            "name": command_name,
            "input": input,
        });
        let handler = handler_id(&self.extension_id, HandlerKind::Command, command_name)?;
        let response = self
            .session
            .invoke_sequential(&handler, event, &invoke_ctx, DEFAULT_INVOKE_TIMEOUT)
            .await?;
        parse_ok_data(&response, event_name, label)
    }
}

#[async_trait::async_trait]
impl CommandHandler for S5rCommandHandler {
    async fn execute(&self, ctx: CommandContext) -> Result<ExtensionCommandResult, ExtensionError> {
        self.invoke_command(
            ctx.call(),
            ctx.command_name(),
            "command",
            json!({
                "command_name": ctx.command_name(),
                "argument": ctx.argument(),
                "working_dir": ctx.working_dir().display().to_string(),
                "session_id": ctx.session_id().to_string(),
                "model": ctx.model(),
            }),
            "command result",
        )
        .await
    }

    async fn complete(
        &self,
        ctx: CommandCompletionContext,
    ) -> Result<CommandCompletions, ExtensionError> {
        self.invoke_command(
            ctx.call(),
            ctx.command_name(),
            "command_complete",
            json!({
                "command_name": ctx.command_name(),
                "argument": ctx.argument(),
                "cursor": ctx.cursor(),
                "working_dir": ctx.working_dir().display().to_string(),
                "session_id": ctx.session_id().to_string(),
                "model": ctx.model(),
            }),
            "command completions",
        )
        .await
    }

    fn supports_argument_completions(&self) -> bool {
        self.command.argument_completions
    }
}

fn build_tool_use_hook_input(ctx: &PreToolUseContext) -> ToolUseHookInput {
    ToolUseHookInput {
        session_id: ctx.session_id().to_string(),
        working_dir: ctx.working_dir().display().to_string(),
        model: ctx.model().clone(),
        tool_call_id: ctx.call_id().to_string(),
        tool_name: ctx.tool_name().to_owned(),
        tool_input: ctx.tool_input().clone(),
        available_tools: ctx.available_tools().to_vec(),
        approval_mode: Some(ctx.approval_mode()),
        planned_resources: ctx
            .planned_resources()
            .iter()
            .map(ResourceAccessDto::from)
            .collect(),
    }
}

s5r_hook_impl!(
    PreToolUseHandler,
    handle,
    PreToolUseContext,
    PreToolUseResult,
    |ctx| build_tool_use_hook_input(&ctx)
);

s5r_hook_impl!(
    ToolInputTransformHandler,
    transform,
    PreToolUseContext,
    ToolInputTransformResult,
    |ctx| build_tool_use_hook_input(&ctx)
);

s5r_hook_impl!(
    PostToolUseHandler,
    handle,
    PostToolUseContext,
    PostToolUseResult,
    |ctx| PostToolUseHookInput {
        session_id: ctx.session_id().to_string(),
        working_dir: ctx.working_dir().display().to_string(),
        model: ctx.model().clone(),
        tool_call_id: ctx.call_id().to_string(),
        tool_name: ctx.tool_name().to_owned(),
        tool_input: ctx.tool_input().clone(),
        tool_result: ctx.tool_result().clone(),
        is_error: ctx.tool_result().is_error,
    }
);

fn clone_shared_messages(
    messages: &[Arc<astrcode_extension_sdk::llm::LlmMessage>],
) -> Vec<astrcode_extension_sdk::llm::LlmMessage> {
    messages.iter().map(|message| (**message).clone()).collect()
}

fn build_provider_hook_input(
    ctx: &ProviderContext,
    include_rewrite_fields: bool,
    include_response_meta: bool,
) -> ProviderHookInput {
    ProviderHookInput {
        request_id: ctx.request_id().to_string(),
        session_id: ctx.session_id().to_string(),
        working_dir: ctx.working_dir().display().to_string(),
        model: ctx.model().clone(),
        messages: clone_shared_messages(ctx.shared_messages()),
        tools: if include_rewrite_fields {
            ctx.tools().to_vec()
        } else {
            Vec::new()
        },
        candidate_models: if include_rewrite_fields {
            ctx.candidate_models()
                .iter()
                .map(CandidateModelDto::from)
                .collect()
        } else {
            Vec::new()
        },
        max_output_tokens: if include_rewrite_fields {
            ctx.max_output_tokens()
        } else {
            None
        },
        response_usage: if include_response_meta {
            ctx.response_usage().cloned()
        } else {
            None
        },
        response_finish_reason: if include_response_meta {
            ctx.response_finish_reason()
        } else {
            None
        },
    }
}

s5r_hook_impl!(
    BeforeProviderRequestHandler,
    handle,
    ProviderContext,
    ProviderRequestEffect,
    |this, ctx| build_provider_hook_input(&ctx, this.session.supports_provider_rewrite(), false),
    |this, resp| parse_before_provider_request_effect(
        resp,
        this.session.supports_provider_rewrite()
    )
);

s5r_hook_impl!(
    AfterProviderResponseHandler,
    handle,
    ProviderContext,
    (),
    |this, ctx| build_provider_hook_input(&ctx, false, this.session.supports_provider_rewrite()),
    |_this, resp| decode_after_provider_response_result(resp)
);

s5r_hook_impl!(
    ProviderRequestErrorHandler,
    handle,
    ProviderRequestErrorContext,
    ProviderRequestErrorEffect,
    |ctx| ProviderRequestErrorHookInput {
        request_id: ctx.request_id().to_string(),
        session_id: ctx.session_id().to_string(),
        working_dir: ctx.working_dir().display().to_string(),
        model: ctx.model().clone(),
        attempt: ctx.attempt(),
        error: ctx.error().clone(),
        messages: clone_shared_messages(ctx.shared_messages()),
        tools: ctx.tools().to_vec(),
        candidate_models: ctx
            .candidate_models()
            .iter()
            .map(CandidateModelDto::from)
            .collect(),
    }
);

#[async_trait::async_trait]
impl ProviderContributionHandler for S5rHookHandler {
    async fn prepare(
        &self,
        ctx: ProviderContext,
    ) -> Result<Option<PreparedProviderContribution>, ExtensionError> {
        let invoke_ctx = require_transport_invoke_ctx(ctx.call())?;
        let input = serialize_hook_input(ProviderContributionHookInput::Prepare {
            request_id: ctx.request_id().to_string(),
            session_id: ctx.session_id().to_string(),
            working_dir: ctx.working_dir().display().to_string(),
            model: ctx.model().clone(),
            messages: clone_shared_messages(ctx.shared_messages()),
        })?;
        let response =
            invoke_hook(&self.session, &self.ext_id, &self.on, &invoke_ctx, input).await?;
        provider_contribution_from_wire(&response)
    }

    async fn acknowledge(&self, ctx: ProviderSettlementContext) -> Result<(), ExtensionError> {
        let invoke_ctx = require_transport_invoke_ctx(ctx.call())?;
        let input = serialize_hook_input(ProviderContributionHookInput::Acknowledge {
            request_id: ctx.request_id().to_string(),
            contribution_id: ctx.contribution_id().to_string(),
            session_id: ctx.session_id().to_string(),
            working_dir: ctx.working_dir().display().to_string(),
            model: ctx.model().clone(),
        })?;
        let response =
            invoke_hook(&self.session, &self.ext_id, &self.on, &invoke_ctx, input).await?;
        if response.effect == HandlerEffect::Ok {
            Ok(())
        } else {
            Err(ExtensionError::Internal(format!(
                "provider contribution acknowledgement returned {:?}, expected ok",
                response.effect
            )))
        }
    }
}

s5r_hook_impl!(
    ContinueAfterStopHandler,
    handle,
    ContinueAfterStopContext,
    ContinueAfterStopResult,
    |ctx| ContinueAfterStopHookInput {
        session_id: ctx.session_id().to_string(),
        working_dir: ctx.working_dir().display().to_string(),
        model: ctx.model().clone(),
        assistant_text: ctx.assistant_text().to_owned(),
        finish_reason: ctx.finish_reason().to_owned(),
        continuations_this_turn: ctx.continuations_this_turn(),
    }
);

s5r_hook_impl!(
    PromptBuildHandler,
    handle,
    PromptBuildContext,
    PromptContributions,
    |ctx| PromptBuildHookInput {
        session_id: ctx.session_id().to_string(),
        working_dir: ctx.working_dir().display().to_string(),
        model: ctx.model().clone(),
    }
);

s5r_hook_impl!(
    PreCompactHandler,
    handle,
    PreCompactContext,
    PreCompactResult,
    |ctx| PreCompactHookInput {
        session_id: ctx.session_id().to_string(),
        working_dir: ctx.working_dir().display().to_string(),
        model: ctx.model().clone(),
        trigger: ctx.trigger(),
        message_count: ctx.message_count(),
        source_messages: ctx.source_messages().to_vec(),
        retained_file_limit: ctx.retained_file_limit(),
    }
);

s5r_hook_impl!(
    PostCompactHandler,
    handle,
    PostCompactContext,
    (),
    |ctx| PostCompactHookInput {
        session_id: ctx.session_id().to_string(),
        working_dir: ctx.working_dir().display().to_string(),
        model: ctx.model().clone(),
        trigger: ctx.trigger(),
        message_count: ctx.message_count(),
        pre_tokens: ctx.pre_tokens(),
        post_tokens: ctx.post_tokens(),
        summary: ctx.summary().to_owned(),
    },
    |resp| decode_post_compact_result(resp)
);

s5r_hook_impl!(
    LifecycleHandler,
    handle,
    LifecycleContext,
    HookResult,
    |ctx| LifecycleHookInput {
        session_id: ctx.session_id().to_string(),
        working_dir: ctx.working_dir().display().to_string(),
        model: ctx.model().clone(),
        mid_turn_user_messages_synced: ctx.mid_turn_user_messages_synced(),
        last_exchange: ctx.last_exchange().map(ExchangeSummaryDto::from),
        metadata: ctx.metadata().cloned(),
        step_index: ctx.step_index(),
        attempt: ctx.attempt(),
        step_end_reason: ctx.step_end_reason().cloned(),
        turn_end_reason: ctx.turn_end_reason().cloned(),
        turn_step_count: ctx.turn_step_count(),
    }
);

s5r_hook_impl!(
    UserMessageEnvelopeHandler,
    handle,
    UserMessageEnvelopeContext,
    UserMessageEnvelopeResult,
    |ctx| UserMessageEnvelopeHookInput {
        session_id: ctx.session_id().to_string(),
        working_dir: ctx.working_dir().display().to_string(),
        model: ctx.model().clone(),
        text: ctx.text().to_owned(),
        attachments: ctx
            .attachments()
            .iter()
            .map(MessageAttachmentDto::from)
            .collect(),
    }
);

struct S5rCustomEventHandler {
    session: Arc<S5rSession>,
    ext_id: String,
    subscription_id: String,
}

#[async_trait::async_trait]
impl CustomEventHandler for S5rCustomEventHandler {
    async fn handle(
        &self,
        ctx: CustomEventContext,
    ) -> Result<CustomEventDisposition, ExtensionError> {
        let invoke_ctx = require_transport_invoke_ctx(ctx.call())?;
        let handler = handler_id(&self.ext_id, HandlerKind::Event, &self.subscription_id)?;
        let result = self
            .session
            .invoke_sequential(
                &handler,
                json!({
                    "input": {
                        "event_id": ctx.event_id(),
                        "session_id": ctx.session_id(),
                        "turn_id": ctx.turn_id(),
                        "seq": ctx.seq(),
                        "source_extension_id": ctx.source_extension_id(),
                        "event_type": ctx.event_type(),
                        "schema_version": ctx.schema_version(),
                        "causation_id": ctx.causation_id(),
                        "cascade_depth": ctx.cascade_depth(),
                        "durable": ctx.is_durable(),
                        "payload": ctx.payload(),
                    }
                }),
                &invoke_ctx,
                DEFAULT_INVOKE_TIMEOUT,
            )
            .await?;
        CustomEventDisposition::try_from(&result)
    }
}

struct S5rServiceHandler {
    session: Arc<S5rSession>,
    key: astrcode_extension_sdk::extension::ServiceKey,
}
#[async_trait::async_trait]
impl astrcode_extension_sdk::extension::ServiceHandler for S5rServiceHandler {
    async fn invoke(
        &self,
        ctx: astrcode_extension_sdk::extension::ServiceContext,
        input: Value,
    ) -> Result<Value, astrcode_extension_sdk::host::HostError> {
        use astrcode_extension_sdk::{
            host::HostError,
            wire::{WireErrorCode, service::ServiceInvocation},
        };
        let id = HandlerId::new(
            ctx.extension_id(),
            HandlerKind::Service,
            &self.key.to_string(),
        )
        .map_err(|e| HostError::new(WireErrorCode::InvalidInput, e))?;
        let invoke_context =
            crate::runner::transport_invoke_context(ctx.host()).ok_or_else(|| {
                HostError::new(
                    WireErrorCode::ContextUnavailable,
                    "service call context is unavailable",
                )
            })?;
        let event = serde_json::to_value(ServiceInvocation {
            caller_extension_id: ctx.caller_extension_id().into(),
            working_dir: ctx.working_dir().map(|p| p.to_string_lossy().into_owned()),
            session_id: ctx.session_id().map(str::to_owned),
            input,
        })
        .map_err(|e| HostError::new(WireErrorCode::SerializationFailed, e.to_string()))?;
        let result = self
            .session
            .invoke_sequential(&id, event, &invoke_context, DEFAULT_INVOKE_TIMEOUT)
            .await
            .map_err(extension_error_to_service_host_error)?;
        if result.effect != HandlerEffect::Ok {
            return Err(HostError::new(
                WireErrorCode::InvalidResponse,
                "invalid service handler result",
            ));
        }
        Ok(result.data)
    }
}

fn extension_error_to_service_host_error(
    error: ExtensionError,
) -> astrcode_extension_sdk::host::HostError {
    use astrcode_extension_sdk::{host::HostError, wire::WireErrorCode};

    match error {
        ExtensionError::Host(host) => host,
        ExtensionError::Timeout(ms) => HostError::new(
            WireErrorCode::Timeout,
            format!("service invocation timed out after {ms}ms"),
        )
        .retryable(true),
        ExtensionError::Cancelled => {
            HostError::new(WireErrorCode::Cancelled, "service invocation cancelled")
        },
        ExtensionError::Draining { extension_id } => HostError::new(
            WireErrorCode::ExtensionDraining,
            format!("service provider {extension_id} is draining"),
        )
        .retryable(true),
        ExtensionError::InvalidInput {
            code,
            message,
            hint,
        } => HostError {
            code,
            message,
            hint,
            retryable: false,
            details: None,
        },
        ExtensionError::Blocked { reason } => {
            HostError::new(WireErrorCode::PermissionDenied, reason)
        },
        ExtensionError::NotFound(message) => {
            HostError::new(WireErrorCode::BackendUnavailable, message)
        },
        other => HostError::new(WireErrorCode::DispatchFailed, other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::{
        event::TurnCompletionReason,
        extension::internal::{HookInput, ProviderPayload, RuntimeHookCallContext},
        llm::{ConfiguredModelInfo, LlmMessage, LlmTokenUsage},
        tool::{ToolDefinition, ToolOrigin},
    };

    use super::*;

    #[test]
    fn provider_hook_input_omits_v1_fields_when_feature_not_negotiated() {
        let rt = HookInput::new(
            RuntimeHookCallContext::new(
                "s-1",
                std::path::PathBuf::from("/workspace"),
                astrcode_extension_sdk::config::ModelSelection {
                    profile_name: "default".into(),
                    model: "primary".into(),
                    provider_kind: "openai".into(),
                },
                None,
            ),
            ProviderPayload::new(
                astrcode_extension_sdk::extension::ProviderRequestId::new("req-1"),
                vec![Arc::new(LlmMessage::user("hi"))],
            ),
        )
        .map_payload(|p| {
            p.with_tools(vec![ToolDefinition {
                name: "read".into(),
                description: "read".into(),
                parameters: serde_json::json!({ "type": "object" }),
                strict: false,
                origin: ToolOrigin::Bundled,
            }])
            .with_candidate_models(vec![ConfiguredModelInfo {
                profile_name: "fast".into(),
                model_id: "mini".into(),
                provider_kind: "openai".into(),
            }])
            .with_max_output_tokens(Some(512))
            .with_response_meta(
                Some(LlmTokenUsage {
                    input_tokens: Some(10),
                    ..Default::default()
                }),
                Some(TurnCompletionReason::Stop),
            )
        });
        let call = astrcode_extension_sdk::testing::HookContextBuilder::new("test-ext")
            .build_provider(Vec::new())
            .call()
            .clone();
        let ctx = astrcode_extension_sdk::extension::internal::author_hook_context(call, &rt);

        let legacy_json =
            serde_json::to_value(build_provider_hook_input(&ctx, false, false)).unwrap();
        let obj = legacy_json.as_object().unwrap();
        for forbidden in [
            "tools",
            "candidate_models",
            "max_output_tokens",
            "response_usage",
            "response_finish_reason",
        ] {
            assert!(
                !obj.contains_key(forbidden),
                "legacy ProviderHookInput must omit {forbidden} when provider_rewrite_v1 is not \
                 negotiated"
            );
        }

        let rewrite_json =
            serde_json::to_value(build_provider_hook_input(&ctx, true, false)).unwrap();
        assert_eq!(rewrite_json["tools"][0]["name"], "read");
        assert_eq!(rewrite_json["candidate_models"][0]["model_id"], "mini");
        assert_eq!(rewrite_json["max_output_tokens"], 512);
        assert!(rewrite_json.get("response_usage").is_none());

        let response_json =
            serde_json::to_value(build_provider_hook_input(&ctx, false, true)).unwrap();
        assert!(response_json.get("tools").is_none());
        assert_eq!(response_json["response_usage"]["input_tokens"], 10);
        assert_eq!(response_json["response_finish_reason"], "stop");
    }

    #[test]
    fn provider_request_effect_rejects_rewrite_without_negotiated_feature() {
        let rewrite_response =
            HandlerResult::from(ProviderRequestEffect::OverrideMaxOutputTokens {
                max_output_tokens: 512,
            });
        let err = parse_before_provider_request_effect(&rewrite_response, false).unwrap_err();
        assert!(err.to_string().contains("provider_rewrite_v1"));
        assert!(parse_before_provider_request_effect(&rewrite_response, true).is_ok());
    }

    #[test]
    fn parse_command_rejects_parent_directory_traversal() {
        let ext_dir = Path::new("/extensions/demo");
        for bad in ["", "   ", "../evil", "bin/../../evil", r"bin\..\evil"] {
            let manifest: ExtensionPackageManifest = serde_json::from_value(json!({
                "extension_id": "demo",
                "protocol": { "s5r": "3.0" },
                "command": [bad]
            }))
            .unwrap();
            assert!(
                parse_command(&manifest, ext_dir).is_err(),
                "command {bad:?} must be rejected"
            );
        }

        let valid: ExtensionPackageManifest = serde_json::from_value(json!({
            "extension_id": "demo",
            "protocol": { "s5r": "3.0" },
            "command": ["./bin/worker", "--flag"]
        }))
        .unwrap();
        let (program, args) = parse_command(&valid, ext_dir).expect("valid relative command");
        assert!(program.ends_with("worker"), "{program}");
        assert_eq!(args, vec!["--flag"]);
    }

    #[test]
    fn service_host_error_preserves_structured_extension_error_codes() {
        use astrcode_extension_sdk::wire::WireErrorCode;

        assert_eq!(
            extension_error_to_service_host_error(ExtensionError::Timeout(250)).code_enum(),
            Some(WireErrorCode::Timeout)
        );
        assert_eq!(
            extension_error_to_service_host_error(ExtensionError::Cancelled).code_enum(),
            Some(WireErrorCode::Cancelled)
        );
        assert_eq!(
            extension_error_to_service_host_error(ExtensionError::Draining {
                extension_id: "ext".into(),
            })
            .code_enum(),
            Some(WireErrorCode::ExtensionDraining)
        );
        assert_eq!(
            extension_error_to_service_host_error(ExtensionError::invalid_input(
                "bad field",
                Some("fix it".into()),
            ))
            .code_enum(),
            Some(WireErrorCode::InvalidInput)
        );
        assert_eq!(
            extension_error_to_service_host_error(ExtensionError::Blocked {
                reason: "denied".into(),
            })
            .code_enum(),
            Some(WireErrorCode::PermissionDenied)
        );
        assert_eq!(
            extension_error_to_service_host_error(ExtensionError::NotFound("gone".into()))
                .code_enum(),
            Some(WireErrorCode::BackendUnavailable)
        );
    }
}
