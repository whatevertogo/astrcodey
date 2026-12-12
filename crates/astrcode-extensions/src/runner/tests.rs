use std::{
    future::Future,
    marker::PhantomData,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use astrcode_core::{
    config::ModelSelection,
    event::EventSender,
    hooks::MessagesRewrite,
    runtime_ports::{
        ProviderRequestAcknowledgements, RuntimePortError, SessionOperationsProvider,
        ToolCatalogCompleteness, ToolCatalogMode, ToolCatalogProvider, ToolCatalogScope,
        TurnExtensionViewProvider, TurnHooks,
    },
    tool::{
        Tool, ToolCapabilities, ToolExecutionContext, ToolPlanningContext,
        access::{HostResource, ResourceLease},
    },
    types::SessionId,
};
#[cfg(unix)]
use astrcode_extension_sdk::host::{
    HostProcessHandleOutput, HostProcessListOutput, HostProcessStartRequest,
};
use astrcode_extension_sdk::{
    WireErrorCode,
    builder::{ExtensionToolDefinition, custom_event, manifest},
    extension::{
        AfterProviderResponseHandler, BeforeProviderRequestHandler, CommandAvailability,
        CommandCompletionContext, CommandCompletionItem, CommandCompletions, CommandContext,
        CommandHandler, ContinueAfterStopContext, ContinueAfterStopHandler,
        ContinueAfterStopOptions, ContinueAfterStopResult, CustomEventDelivery, Extension,
        ExtensionCall, ExtensionCapability, ExtensionCommandResult, ExtensionError,
        ExtensionHttpDispatchRequest, ExtensionHttpHandler, ExtensionHttpMethod,
        ExtensionHttpRequest, ExtensionHttpResponse, ExtensionHttpRoute, ExtensionManifest,
        ExtensionStartContext, ExtensionStopContext, HookMode, HookResult, HttpContext,
        LifecycleContext, LifecycleEvent, LifecycleHandler, LlmErrorSummary, PostCompactContext,
        PostCompactHandler, PostToolUseContext, PostToolUseHandler, PostToolUseResult,
        PreCompactContext, PreCompactHandler, PreCompactResult, PreToolUseAdmission,
        PreToolUseContext, PreToolUseHandler, PreToolUseResult, ProviderContext,
        ProviderContributionId, ProviderRequestEffect, ProviderRequestErrorContext,
        ProviderRequestErrorEffect, ProviderRequestErrorHandler, ProviderRequestErrorOptions,
        ProviderRequestId, Registrar, SlashCommand, StopReason, ToolContext, ToolDiscovery,
        ToolDiscoveryContext, ToolDiscoveryHandler, ToolHandler, ToolHookTarget,
        ToolInputTransformHandler, ToolInputTransformResult, ToolPlanContext,
        UserMessageEnvelopeContext, UserMessageEnvelopeHandler, UserMessageEnvelopeResult,
        internal::{
            ContinueAfterStopPayload, HookInput, PostCompactPayload, PreToolUsePayload,
            ProviderPayload, ProviderRequestErrorPayload, RuntimeContinueAfterStopContext,
            RuntimeHookCallContext, RuntimePreToolUseContext, RuntimeProviderSettlementContext,
            RuntimeUserMessageEnvelopeContext, UserMessageEnvelopePayload, wait_extension_tasks,
        },
    },
    host::{ExtensionHost, HostSessionStateReadRequest},
    tool::{
        ToolDefinition, ToolExecutionPolicy, ToolExecutionResult, ToolOrigin, ToolPlan, ToolResult,
    },
};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{Notify, mpsc};

use super::{
    ExtensionHttpDispatchResult, ExtensionRunner, ExtensionRuntimeState, RegisteredSourceExtension,
    SourceGenerationEntry,
};
use crate::host_router::{HostBackends, HostRouter, build_host_router_with_public_http_dispatcher};

fn extension_manifest(
    id: impl Into<String>,
    capabilities: &[ExtensionCapability],
) -> ExtensionManifest {
    capabilities
        .iter()
        .copied()
        .fold(
            manifest(id)
                .version("test")
                .description("Extension runner test probe"),
            |manifest, capability| manifest.capability(capability),
        )
        .build()
}

type BoxFutureResult<T> = Pin<Box<dyn Future<Output = Result<T, ExtensionError>> + Send>>;
type RegisterFn = Mutex<Option<Box<dyn FnOnce(&mut Registrar) + Send>>>;
type StartFn = Mutex<Option<Box<dyn FnOnce(ExtensionStartContext) -> BoxFutureResult<()> + Send>>>;
type StopFn = Mutex<Option<Box<dyn FnOnce(ExtensionStopContext) -> BoxFutureResult<()> + Send>>>;

struct TestExtension {
    manifest: ExtensionManifest,
    register: RegisterFn,
    start: StartFn,
    stop: StopFn,
}

impl TestExtension {
    fn new(id: impl Into<String>, capabilities: &[ExtensionCapability]) -> Self {
        Self {
            manifest: extension_manifest(id, capabilities),
            register: Mutex::new(None),
            start: Mutex::new(None),
            stop: Mutex::new(None),
        }
    }

    fn with_register(self, f: impl FnOnce(&mut Registrar) + Send + 'static) -> Self {
        *self.register.lock().unwrap() = Some(Box::new(f));
        self
    }

    fn with_start<F, Fut>(self, f: F) -> Self
    where
        F: FnOnce(ExtensionStartContext) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), ExtensionError>> + Send + 'static,
    {
        *self.start.lock().unwrap() = Some(Box::new(move |ctx| Box::pin(f(ctx))));
        self
    }

    fn with_stop<F, Fut>(self, f: F) -> Self
    where
        F: FnOnce(ExtensionStopContext) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), ExtensionError>> + Send + 'static,
    {
        *self.stop.lock().unwrap() = Some(Box::new(move |ctx| Box::pin(f(ctx))));
        self
    }

    fn arc(self) -> Arc<dyn Extension> {
        Arc::new(self)
    }
}

#[async_trait::async_trait]
impl Extension for TestExtension {
    fn manifest(&self) -> ExtensionManifest {
        self.manifest.clone()
    }

    fn register(&self, registrar: &mut Registrar) {
        let register = self.register.lock().unwrap().take();
        if let Some(register) = register {
            register(registrar);
        }
    }

    async fn start(&self, ctx: ExtensionStartContext) -> Result<(), ExtensionError> {
        let start = self.start.lock().unwrap().take();
        if let Some(start) = start {
            start(ctx).await
        } else {
            Ok(())
        }
    }

    async fn stop(&self, ctx: ExtensionStopContext) -> Result<(), ExtensionError> {
        let stop = self.stop.lock().unwrap().take();
        if let Some(stop) = stop {
            stop(ctx).await
        } else {
            Ok(())
        }
    }
}

macro_rules! fn_handlers {
    ($($fn_name:ident => $trait:ident::$method:ident($ctx:ty) -> $ret:ty;)*) => {
        $(
            fn $fn_name<F, Fut>(f: F) -> Arc<dyn $trait>
            where
                F: Fn($ctx) -> Fut + Send + Sync + 'static,
                Fut: Future<Output = Result<$ret, ExtensionError>> + Send + 'static,
            {
                struct Adapter<G, GFut>(G, PhantomData<fn() -> GFut>);

                #[async_trait::async_trait]
                impl<G, GFut> $trait for Adapter<G, GFut>
                where
                    G: Fn($ctx) -> GFut + Send + Sync + 'static,
                    GFut: Future<Output = Result<$ret, ExtensionError>> + Send + 'static,
                {
                    async fn $method(&self, ctx: $ctx) -> Result<$ret, ExtensionError> {
                        (self.0)(ctx).await
                    }
                }

                Arc::new(Adapter::<F, Fut>(f, PhantomData))
            }
        )*
    };
}

fn_handlers! {
    pre_tool_handler => PreToolUseHandler::handle(PreToolUseContext) -> PreToolUseResult;
    tool_input_transform_handler => ToolInputTransformHandler::transform(PreToolUseContext) -> ToolInputTransformResult;
    before_provider_handler => BeforeProviderRequestHandler::handle(ProviderContext) -> ProviderRequestEffect;
    after_provider_handler => AfterProviderResponseHandler::handle(ProviderContext) -> ();
    provider_request_error_handler => ProviderRequestErrorHandler::handle(ProviderRequestErrorContext) -> ProviderRequestErrorEffect;
    post_compact_handler => PostCompactHandler::handle(PostCompactContext) -> ();
    lifecycle_handler => LifecycleHandler::handle(LifecycleContext) -> HookResult;
    continue_after_stop_handler => ContinueAfterStopHandler::handle(ContinueAfterStopContext) -> ContinueAfterStopResult;
    user_message_envelope_handler => UserMessageEnvelopeHandler::handle(UserMessageEnvelopeContext) -> UserMessageEnvelopeResult;
    http_handler => ExtensionHttpHandler::handle(HttpContext) -> ExtensionHttpResponse;
    tool_discovery_handler => ToolDiscoveryHandler::discover(ToolDiscoveryContext) -> ToolDiscovery;
}

fn tool_handler<F, Fut>(plan: ToolPlan, execute: F) -> Arc<dyn ToolHandler>
where
    F: Fn(ToolContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<ToolExecutionResult, ExtensionError>> + Send + 'static,
{
    struct Adapter<G, GFut>(ToolPlan, G, PhantomData<fn() -> GFut>);

    #[async_trait::async_trait]
    impl<G, GFut> ToolHandler for Adapter<G, GFut>
    where
        G: Fn(ToolContext) -> GFut + Send + Sync + 'static,
        GFut: Future<Output = Result<ToolExecutionResult, ExtensionError>> + Send + 'static,
    {
        async fn plan(&self, _ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
            Ok(self.0.clone())
        }

        async fn execute(&self, ctx: ToolContext) -> Result<ToolExecutionResult, ExtensionError> {
            (self.1)(ctx).await
        }
    }

    Arc::new(Adapter::<F, Fut>(plan, execute, PhantomData))
}

async fn await_within<F: Future>(timeout: Duration, fut: F, msg: &str) -> F::Output {
    tokio::time::timeout(timeout, fut).await.expect(msg)
}

async fn assert_pending<F: Future>(timeout: Duration, fut: F, msg: &str) {
    assert!(tokio::time::timeout(timeout, fut).await.is_err(), "{msg}");
}

fn simple_tool_def(name: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.into(),
        description: String::new(),
        parameters: json!({"type": "object"}),
        strict: false,
        origin: ToolOrigin::Extension,
    }
}

async fn first_tool(runner: &ExtensionRunner) -> Arc<dyn Tool> {
    runner
        .tool_catalog_snapshot_typed("D:/workspace")
        .await
        .tools
        .into_iter()
        .next()
        .unwrap()
}

async fn find_tool(runner: &ExtensionRunner, name: &str) -> Arc<dyn Tool> {
    runner
        .tool_catalog_snapshot_typed("D:/workspace")
        .await
        .tools
        .into_iter()
        .find(|tool| tool.definition().name == name)
        .unwrap()
}

fn tool_exec_ctx(resource: HostResource, capabilities: ToolCapabilities) -> ToolExecutionContext {
    ToolExecutionContext::new("session".into(), "D:/workspace", None, None, capabilities)
        .with_resource_lease(ResourceLease::from_plan(&ToolPlan::host(resource)))
}

fn source_start(
    extension: Arc<dyn Extension>,
    key: &str,
    fingerprint: &str,
) -> SourceGenerationEntry {
    SourceGenerationEntry::Start {
        extension,
        key: key.into(),
        fingerprint: fingerprint.into(),
        config: json!({}),
    }
}

async fn commit_source_generation(
    runner: &Arc<ExtensionRunner>,
    entries: Vec<SourceGenerationEntry>,
) -> Result<(), ExtensionError> {
    let tx = runner.begin_source_transaction().await;
    runner
        .prepare_source_generation(tx, entries, None)
        .await?
        .commit_with(|_| {})
        .await;
    Ok(())
}

fn state_probe_tool() -> Arc<dyn ToolHandler> {
    tool_handler(ToolPlan::host(HostResource::Session), |ctx| async move {
        Ok(ToolExecutionResult::from(ToolResult::text(
            ctx.paths().session_data_dir().is_ok().to_string(),
            false,
            Default::default(),
        )))
    })
}

fn state_probe_extension() -> Arc<dyn Extension> {
    TestExtension::new("state-probe", &[])
        .with_register(|reg| reg.tool(simple_tool_def("stateProbe"), state_probe_tool()))
        .arc()
}

fn model_probe_extension(model_allowed: bool, session_control_allowed: bool) -> Arc<dyn Extension> {
    let capabilities: &[ExtensionCapability] = match (model_allowed, session_control_allowed) {
        (true, true) => &[
            ExtensionCapability::Model,
            ExtensionCapability::SessionControl,
        ],
        (true, false) => &[ExtensionCapability::Model],
        (false, true) => &[ExtensionCapability::SessionControl],
        (false, false) => &[],
    };
    TestExtension::new("model-probe", capabilities)
        .with_register(|reg| {
            reg.tool(
                simple_tool_def("modelProbe"),
                tool_handler(ToolPlan::host(HostResource::Model), |ctx| async move {
                    Ok(ToolExecutionResult::from(ToolResult::text(
                        ctx.model_id().is_some().to_string(),
                        false,
                        Default::default(),
                    )))
                }),
            );
        })
        .arc()
}

fn managed_task_extension(
    started: Arc<AtomicUsize>,
    stopped: Arc<AtomicUsize>,
    task_stopped: Arc<AtomicBool>,
    expected_reason: StopReason,
) -> Arc<dyn Extension> {
    let stop_task_stopped = Arc::clone(&task_stopped);
    TestExtension::new("managed-task", &[])
        .with_start(move |ctx| async move {
            started.fetch_add(1, Ordering::SeqCst);
            let shutdown = ctx.cancellation().clone();
            ctx.tasks().spawn("wait-for-stop", async move {
                shutdown.cancelled().await;
                task_stopped.store(true, Ordering::SeqCst);
            });
            Ok(())
        })
        .with_stop(move |ctx| async move {
            assert_eq!(ctx.reason(), expected_reason);
            assert!(stop_task_stopped.load(Ordering::SeqCst));
            stopped.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .arc()
}

fn generation_probe_extension(
    label: &'static str,
    stopped: Arc<AtomicUsize>,
    call_started: Option<Arc<Notify>>,
    lifecycle: Option<Arc<Mutex<Vec<&'static str>>>>,
) -> Arc<dyn Extension> {
    let start_lifecycle = lifecycle.clone();
    TestExtension::new("generation-probe", &[ExtensionCapability::ToolIntercept])
        .with_register(move |reg| {
            reg.on_tool_input_transform(
                0,
                tool_input_transform_handler(move |ctx| {
                    let call_started = call_started.clone();
                    async move {
                        if let Some(call_started) = &call_started {
                            call_started.notify_one();
                            ctx.cancellation().cancelled().await;
                        }
                        Ok(ToolInputTransformResult::Replace {
                            tool_input: json!({ "generation": label }),
                        })
                    }
                }),
            );
        })
        .with_start(move |_| async move {
            if let Some(lifecycle) = &start_lifecycle {
                lifecycle.lock().unwrap().push(label);
            }
            Ok(())
        })
        .with_stop(move |_| async move {
            if let Some(lifecycle) = &lifecycle {
                lifecycle.lock().unwrap().push(match label {
                    "v1" => "v1_stop",
                    "v2" => "v2_stop",
                    other => other,
                });
            }
            stopped.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .arc()
}

fn continue_after_stop_extension(
    id: &'static str,
    options: ContinueAfterStopOptions,
    calls: Arc<AtomicUsize>,
) -> Arc<dyn Extension> {
    TestExtension::new(id, &[ExtensionCapability::TurnContinuationControl])
        .with_register(move |reg| {
            reg.on_continue_after_stop(
                0,
                options,
                continue_after_stop_handler(move |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async { Ok(ContinueAfterStopResult::ContinueOneStep) }
                }),
            );
        })
        .arc()
}

fn user_message_envelope_extension(
    id: &'static str,
    priority: i32,
    result: UserMessageEnvelopeResult,
    calls: Arc<AtomicUsize>,
) -> Arc<dyn Extension> {
    TestExtension::new(id, &[ExtensionCapability::ProviderRequest])
        .with_register(move |reg| {
            reg.on_user_message_envelope(
                priority,
                user_message_envelope_handler(move |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let result = result.clone();
                    async move { Ok(result) }
                }),
            );
        })
        .arc()
}

#[derive(Debug, PartialEq, Eq)]
struct StartupContextSnapshot {
    extension_id: String,
    startup_working_dir: Option<PathBuf>,
    global_data_dir: Option<PathBuf>,
    session_context_available: bool,
    config_version: Option<u64>,
    cancelled: bool,
}

struct HttpProbeHandler;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpProbeBody {
    name: String,
}

#[async_trait::async_trait]
impl ExtensionHttpHandler for HttpProbeHandler {
    async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        let request = ctx.request();
        if request.query.as_deref() == Some("invalid-status") {
            return Ok(ExtensionHttpResponse {
                status: 99,
                body: serde_json::Value::Null,
            });
        }
        let body_name = if request.body.is_null() {
            None
        } else {
            Some(ctx.json::<HttpProbeBody>()?.name)
        };
        Ok(ExtensionHttpResponse::json(
            201,
            json!({
                "extensionId": ctx.extension_id(),
                "routePath": ctx.route().path,
                "requestPath": request.path,
                "pathParams": request.path_params,
                "query": request.query,
                "body": request.body,
                "bodyName": body_name,
            }),
        ))
    }
}

fn http_probe_extension(
    id: &str,
    capabilities: &[ExtensionCapability],
    route: ExtensionHttpRoute,
) -> Arc<dyn Extension> {
    TestExtension::new(id, capabilities)
        .with_register(move |reg| reg.http_route(route, Arc::new(HttpProbeHandler)))
        .arc()
}

async fn generation_http_label(host: &ExtensionHost) -> Result<String, ExtensionError> {
    let response = host
        .extension_http()?
        .dispatch_public(ExtensionHttpDispatchRequest::new(
            ExtensionHttpMethod::Get,
            "/generation",
        ))
        .await?;
    response.body["generation"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| ExtensionError::Internal("missing generation label".into()))
}

struct CommandProbe {
    label: &'static str,
    argument_completions: bool,
}

#[async_trait::async_trait]
impl CommandHandler for CommandProbe {
    async fn execute(
        &self,
        _ctx: CommandContext,
    ) -> Result<ExtensionCommandResult, ExtensionError> {
        Ok(ExtensionCommandResult::handled(self.label))
    }

    async fn complete(
        &self,
        ctx: CommandCompletionContext,
    ) -> Result<CommandCompletions, ExtensionError> {
        if !self.argument_completions {
            return Ok(CommandCompletions::default());
        }
        Ok(CommandCompletions {
            items: vec![CommandCompletionItem {
                label: format!("{}:{}:{}", self.label, ctx.argument(), ctx.cursor()),
                insert_text: self.label.into(),
                detail: Some(format!(
                    "{}:{}:{}:{}:{}:{}",
                    ctx.extension_id(),
                    ctx.session_id(),
                    ctx.command_name(),
                    ctx.working_dir().display(),
                    ctx.model().model,
                    ctx.paths()
                        .session_data_dir()
                        .ok()
                        .map(|path| path.display().to_string())
                        .unwrap_or_default(),
                )),
            }],
            truncated: false,
        })
    }

    fn supports_argument_completions(&self) -> bool {
        self.argument_completions
    }
}

fn command_probe_extension(
    id: &'static str,
    command_name: &'static str,
    priority: i32,
    argument_completions: bool,
) -> Arc<dyn Extension> {
    TestExtension::new(id, &[])
        .with_register(move |reg| {
            reg.command(
                SlashCommand {
                    name: command_name.into(),
                    description: format!("{id} command"),
                    args_schema: None,
                    requires_idle: false,
                    argument_completions,
                    priority,
                    availability: CommandAvailability::AllTransports,
                },
                Arc::new(CommandProbe {
                    label: id,
                    argument_completions,
                }),
            );
        })
        .arc()
}

struct ExecuteOnlyCommandProbe;

#[async_trait::async_trait]
impl CommandHandler for ExecuteOnlyCommandProbe {
    async fn execute(
        &self,
        _ctx: CommandContext,
    ) -> Result<ExtensionCommandResult, ExtensionError> {
        Ok(ExtensionCommandResult::handled("execute-only"))
    }
}

struct RegistrationProbeHandler;

macro_rules! impl_probe_handlers {
    ($($trait:ident($ctx:ty) -> $ret:ty = $val:expr;)*) => {
        $(
            #[async_trait::async_trait]
            impl $trait for RegistrationProbeHandler {
                async fn handle(&self, _ctx: $ctx) -> Result<$ret, ExtensionError> {
                    Ok($val)
                }
            }
        )*
    };
}

impl_probe_handlers! {
    PreCompactHandler(PreCompactContext) -> PreCompactResult = PreCompactResult::Allow;
    UserMessageEnvelopeHandler(UserMessageEnvelopeContext) -> UserMessageEnvelopeResult = UserMessageEnvelopeResult::Allow;
    BeforeProviderRequestHandler(ProviderContext) -> ProviderRequestEffect = ProviderRequestEffect::Allow;
    AfterProviderResponseHandler(ProviderContext) -> () = ();
    PreToolUseHandler(PreToolUseContext) -> PreToolUseResult = PreToolUseResult::Allow;
    PostToolUseHandler(PostToolUseContext) -> PostToolUseResult = PostToolUseResult::Allow;
    ContinueAfterStopHandler(ContinueAfterStopContext) -> ContinueAfterStopResult = ContinueAfterStopResult::EndTurn;
    LifecycleHandler(LifecycleContext) -> HookResult = HookResult::Allow;
    ExtensionHttpHandler(HttpContext) -> ExtensionHttpResponse = ExtensionHttpResponse::json(200, json!({ "ok": true }));
}

fn runtime_hook_call() -> RuntimeHookCallContext {
    RuntimeHookCallContext::new(
        "session",
        "D:/workspace",
        ModelSelection::simple("model"),
        None,
    )
    .with_turn_id("turn")
}

fn continue_after_stop_ctx(continuations_this_turn: u32) -> RuntimeContinueAfterStopContext {
    HookInput::new(
        runtime_hook_call(),
        ContinueAfterStopPayload::new("done", "stop", continuations_this_turn),
    )
}

fn user_message_envelope_ctx(text: &str) -> RuntimeUserMessageEnvelopeContext {
    HookInput::new(
        runtime_hook_call(),
        UserMessageEnvelopePayload::new(text, Vec::new()),
    )
}

fn pre_tool_use_ctx(tool_name: &str, tool_input: serde_json::Value) -> RuntimePreToolUseContext {
    HookInput::new(
        runtime_hook_call(),
        PreToolUsePayload::new(
            "call-1".into(),
            tool_name,
            tool_input,
            astrcode_core::permission::ApprovalMode::Manual,
            Vec::new(),
        ),
    )
}

fn command_ctx() -> RuntimeHookCallContext {
    RuntimeHookCallContext::new(
        "session",
        ".",
        ModelSelection::simple("mock"),
        Some(PathBuf::from("/tmp/session-store")),
    )
}

#[tokio::test]
async fn privileged_registrations_require_their_declared_capabilities() {
    type CapabilityCase = (&'static str, ExtensionCapability, fn(&mut Registrar));
    let cases: [CapabilityCase; 9] = [
        ("event", ExtensionCapability::EmitCustomEvents, |reg| {
            reg.declare_custom_event(custom_event("probe").build());
        }),
        ("compact", ExtensionCapability::SessionHistory, |reg| {
            reg.on_pre_compact(0, Arc::new(RegistrationProbeHandler));
        }),
        (
            "user_message_envelope",
            ExtensionCapability::ProviderRequest,
            |reg| reg.on_user_message_envelope(0, Arc::new(RegistrationProbeHandler)),
        ),
        ("provider", ExtensionCapability::ProviderRequest, |reg| {
            reg.on_before_provider_request(
                HookMode::Advisory,
                0,
                Arc::new(RegistrationProbeHandler),
            );
        }),
        ("provider", ExtensionCapability::ProviderRequest, |reg| {
            reg.on_after_provider_response(0, Arc::new(RegistrationProbeHandler));
        }),
        ("pre_tool_use", ExtensionCapability::ToolIntercept, |reg| {
            reg.on_pre_tool_use(0, Arc::new(RegistrationProbeHandler));
        }),
        ("post_tool_use", ExtensionCapability::ToolIntercept, |reg| {
            reg.on_post_tool_use(HookMode::Blocking, 0, Arc::new(RegistrationProbeHandler));
        }),
        (
            "continue_after_stop",
            ExtensionCapability::TurnContinuationControl,
            |reg| {
                reg.on_continue_after_stop(
                    0,
                    ContinueAfterStopOptions::default(),
                    Arc::new(RegistrationProbeHandler),
                );
            },
        ),
        ("http_route", ExtensionCapability::PublicHttp, |reg| {
            reg.http_route(
                ExtensionHttpRoute::public(ExtensionHttpMethod::Get, "/status"),
                Arc::new(RegistrationProbeHandler),
            );
        }),
    ];

    for (hook, capability, register) in cases {
        let error = ExtensionRunner::new(Duration::from_secs(1))
            .register(
                TestExtension::new("registration-probe", &[])
                    .with_register(register)
                    .arc(),
            )
            .await
            .expect_err("privileged registration must declare its capability");
        assert!(matches!(
            error,
            ExtensionError::MissingCapability {
                hook: actual_hook,
                capability: actual_capability,
                ..
            } if actual_hook == hook && actual_capability == capability
        ));

        ExtensionRunner::new(Duration::from_secs(1))
            .register(
                TestExtension::new("registration-probe", &[capability])
                    .with_register(register)
                    .arc(),
            )
            .await
            .expect("declared capability must allow registration");
    }
}

#[tokio::test]
async fn only_turn_entry_lifecycle_events_may_block() {
    let blocking_lifecycle = |event: LifecycleEvent| {
        TestExtension::new("lifecycle-mode-probe", &[])
            .with_register(move |reg| {
                reg.on_lifecycle(
                    event,
                    HookMode::Blocking,
                    0,
                    Arc::new(RegistrationProbeHandler),
                );
            })
            .arc()
    };

    for event in [LifecycleEvent::TurnStart, LifecycleEvent::UserPromptSubmit] {
        ExtensionRunner::new(Duration::from_secs(1))
            .register(blocking_lifecycle(event))
            .await
            .expect("turn-entry lifecycle event may block");
    }

    for event in [
        LifecycleEvent::SessionStart,
        LifecycleEvent::SessionResume,
        LifecycleEvent::TurnEnd,
        LifecycleEvent::StepEnd,
        LifecycleEvent::SessionShutdown,
        LifecycleEvent::SessionDeleted,
    ] {
        let error = ExtensionRunner::new(Duration::from_secs(1))
            .register(blocking_lifecycle(event.clone()))
            .await
            .expect_err("observe-only lifecycle event must reject blocking mode");
        assert!(matches!(
            error,
            ExtensionError::InvalidLifecycleMode {
                event: actual_event,
                ..
            } if actual_event == event
        ));
    }
}

#[tokio::test]
async fn unregister_stops_extension_and_managed_tasks() {
    let started = Arc::new(AtomicUsize::new(0));
    let stopped = Arc::new(AtomicUsize::new(0));
    let task_stopped = Arc::new(AtomicBool::new(false));
    let runner = ExtensionRunner::new(Duration::from_secs(1));

    let registered = runner
        .register(managed_task_extension(
            Arc::clone(&started),
            Arc::clone(&stopped),
            Arc::clone(&task_stopped),
            StopReason::Disabled,
        ))
        .await
        .unwrap();
    assert!(registered);

    let unregistered = runner
        .unregister("managed-task", StopReason::Disabled)
        .await
        .unwrap();
    assert!(unregistered);
    assert!(runner.shutdown().await.is_empty());
    assert_eq!(started.load(Ordering::SeqCst), 1);
    assert_eq!(stopped.load(Ordering::SeqCst), 1);
    assert!(task_stopped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn cached_extension_tool_does_not_hold_retired_generation_alive() {
    let stopped = Arc::new(AtomicUsize::new(0));
    let stop_counter = Arc::clone(&stopped);
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner
        .register(
            TestExtension::new("tool-retirement-probe", &[])
                .with_register(|reg| {
                    reg.tool(simple_tool_def("retirementProbe"), state_probe_tool());
                })
                .with_stop(move |_| async move {
                    stop_counter.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
                .arc(),
        )
        .await
        .unwrap();
    let cached_tool = find_tool(&runner, "retirementProbe").await;

    assert!(
        runner
            .unregister("tool-retirement-probe", StopReason::Reload)
            .await
            .unwrap()
    );
    await_within(
        Duration::from_secs(1),
        async {
            while stopped.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        },
        "cached tool wrapper must not block extension retirement",
    )
    .await;
    assert_eq!(stopped.load(Ordering::SeqCst), 1);

    let result = cached_tool
        .execute(
            json!({}),
            &ToolExecutionContext::new(
                "session".into(),
                "D:/workspace",
                None,
                None,
                ToolCapabilities::default(),
            ),
        )
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("is not available"));
    assert_eq!(
        result.metadata.get("extensionId"),
        Some(&json!("tool-retirement-probe"))
    );
    assert!(runner.shutdown().await.is_empty());
}

#[tokio::test]
async fn reload_cancels_active_call_before_pinned_generation_retires() {
    let version_one_stops = Arc::new(AtomicUsize::new(0));
    let version_two_stops = Arc::new(AtomicUsize::new(0));
    let version_one_call_started = Arc::new(Notify::new());
    let lifecycle = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(ExtensionRunner::new(Duration::from_secs(5)));

    runner
        .register(generation_probe_extension(
            "v1",
            Arc::clone(&version_one_stops),
            Some(Arc::clone(&version_one_call_started)),
            Some(Arc::clone(&lifecycle)),
        ))
        .await
        .unwrap();
    let version_one_view = runner.extension_view().await;
    let version_one_generation = version_one_view.generation();
    let active_call_view = runner.extension_view().await;
    assert_eq!(active_call_view.generation(), version_one_generation);
    let mut active_call = tokio::spawn(async move {
        active_call_view
            .transform_tool_input(pre_tool_use_ctx("probe", json!({})))
            .await
    });
    await_within(
        Duration::from_secs(1),
        version_one_call_started.notified(),
        "v1 handler should begin before reload",
    )
    .await;

    let removed = await_within(
        Duration::from_secs(1),
        runner.unregister("generation-probe", StopReason::Reload),
        "unregister must not wait for an in-flight generation",
    )
    .await
    .unwrap();
    assert!(removed);

    let mut register_version_two = {
        let runner = Arc::clone(&runner);
        let lifecycle = Arc::clone(&lifecycle);
        let version_two_stops = Arc::clone(&version_two_stops);
        tokio::spawn(async move {
            runner
                .register(generation_probe_extension(
                    "v2",
                    version_two_stops,
                    None,
                    Some(lifecycle),
                ))
                .await
        })
    };

    let version_one_result = await_within(
        Duration::from_secs(1),
        &mut active_call,
        "reload must cancel the active v1 call before its pinned view is released",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(version_one_result, json!({ "generation": "v1" }));
    assert_eq!(version_one_stops.load(Ordering::SeqCst), 0);
    assert_eq!(lifecycle.lock().unwrap().as_slice(), &["v1"]);
    assert_pending(
        Duration::from_millis(50),
        &mut register_version_two,
        "replacement must wait for the old published view",
    )
    .await;

    drop(version_one_view);
    assert!(
        await_within(
            Duration::from_secs(1),
            &mut register_version_two,
            "v2 registration should resume after v1 retirement",
        )
        .await
        .unwrap()
        .unwrap()
    );
    assert_eq!(version_one_stops.load(Ordering::SeqCst), 1);
    assert_eq!(
        lifecycle.lock().unwrap().as_slice(),
        &["v1", "v1_stop", "v2"]
    );

    let version_two_view = runner.extension_view().await;
    assert!(version_two_view.generation() > version_one_generation);
    let turn_view = runner.turn_extension_view();
    assert_eq!(turn_view.generation(), version_two_view.generation());
    assert_eq!(turn_view.revision(), version_two_view.generation());
    let version_two_result = version_two_view
        .transform_tool_input(pre_tool_use_ctx("probe", json!({})))
        .await
        .unwrap();
    assert_eq!(version_two_result, json!({ "generation": "v2" }));

    drop(version_two_view);
    drop(turn_view);
    assert!(runner.shutdown().await.is_empty());
    assert_eq!(version_one_stops.load(Ordering::SeqCst), 1);
    assert_eq!(version_two_stops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancelled_start_hands_registration_to_the_retirement_barrier() {
    let startup_tasks = Arc::new(Mutex::new(None));
    let write_started = Arc::new(Notify::new());
    let write_release = Arc::new(Notify::new());
    let stop_entered = Arc::new(Notify::new());
    let stop_release = Arc::new(Notify::new());
    let stop_reason = Arc::new(Mutex::new(None));
    let version_one_stops = Arc::new(AtomicUsize::new(0));
    let version_two_stops = Arc::new(AtomicUsize::new(0));
    let lifecycle = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(ExtensionRunner::new(Duration::from_secs(1)));

    let registration = {
        let runner = Arc::clone(&runner);
        let tasks_slot = Arc::clone(&startup_tasks);
        let write_started = Arc::clone(&write_started);
        let write_release = Arc::clone(&write_release);
        let start_lifecycle = Arc::clone(&lifecycle);
        let stop_entered = Arc::clone(&stop_entered);
        let stop_release = Arc::clone(&stop_release);
        let stop_reason = Arc::clone(&stop_reason);
        let stops = Arc::clone(&version_one_stops);
        let stop_lifecycle = Arc::clone(&lifecycle);
        let extension = TestExtension::new("generation-probe", &[])
            .with_start(move |ctx| async move {
                let tasks = ctx.tasks().clone();
                *tasks_slot.lock().unwrap() = Some(tasks.clone());
                tasks
                    .run_to_completion("startup-write", async move {
                        write_started.notify_one();
                        write_release.notified().await;
                        start_lifecycle.lock().unwrap().push("write_done");
                    })
                    .await
                    .map_err(|error| ExtensionError::Internal(error.to_string()))
            })
            .with_stop(move |ctx| async move {
                *stop_reason.lock().unwrap() = Some(ctx.reason());
                stop_entered.notify_one();
                stop_release.notified().await;
                stop_lifecycle.lock().unwrap().push("v1_stop");
                stops.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .arc();
        tokio::spawn(async move { runner.register(extension).await })
    };
    await_within(
        Duration::from_secs(1),
        write_started.notified(),
        "startup must-finish write should begin",
    )
    .await;
    registration.abort();
    assert!(registration.await.unwrap_err().is_cancelled());

    let mut replacement = {
        let runner = Arc::clone(&runner);
        let lifecycle = Arc::clone(&lifecycle);
        let version_two_stops = Arc::clone(&version_two_stops);
        tokio::spawn(async move {
            runner
                .register(generation_probe_extension(
                    "v2",
                    version_two_stops,
                    None,
                    Some(lifecycle),
                ))
                .await
        })
    };
    assert_pending(
        Duration::from_millis(50),
        &mut replacement,
        "replacement must wait for the cancelled start's must-finish write",
    )
    .await;

    write_release.notify_one();
    await_within(
        Duration::from_secs(1),
        stop_entered.notified(),
        "cancelled registration should run StartupFailed cleanup",
    )
    .await;
    assert_eq!(
        *stop_reason.lock().unwrap(),
        Some(StopReason::StartupFailed)
    );
    assert_eq!(lifecycle.lock().unwrap().as_slice(), &["write_done"]);
    assert_pending(
        Duration::from_millis(50),
        &mut replacement,
        "replacement must wait until StartupFailed stop finishes",
    )
    .await;

    stop_release.notify_one();
    assert!(
        await_within(
            Duration::from_secs(1),
            &mut replacement,
            "replacement should resume after startup retirement",
        )
        .await
        .unwrap()
        .unwrap()
    );
    assert_eq!(version_one_stops.load(Ordering::SeqCst), 1);
    assert_eq!(
        lifecycle.lock().unwrap().as_slice(),
        &["write_done", "v1_stop", "v2"]
    );
    let tasks = startup_tasks
        .lock()
        .unwrap()
        .clone()
        .expect("startup should expose its task owner");
    assert!(wait_extension_tasks(&tasks, Duration::from_millis(10)).await);
    assert!(matches!(
        tasks.run_to_completion("late-write", async {}).await,
        Err(astrcode_extension_sdk::extension::ExtensionTaskError::ShuttingDown { .. })
    ));

    assert!(runner.shutdown().await.is_empty());
    assert_eq!(version_one_stops.load(Ordering::SeqCst), 1);
    assert_eq!(version_two_stops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn panicking_source_start_finishes_rollback_before_the_next_reconcile() {
    async fn panic_start(_ctx: ExtensionStartContext) -> Result<(), ExtensionError> {
        panic!("injected source candidate start panic")
    }

    let stop_entered = Arc::new(Notify::new());
    let stop_release = Arc::new(Notify::new());
    let replacement_waiting = Arc::new(Notify::new());
    let replacement_started = Arc::new(AtomicBool::new(false));
    let runner = Arc::new(ExtensionRunner::new(Duration::from_secs(1)));

    let failed_candidate = {
        let runner = Arc::clone(&runner);
        let stop_entered = Arc::clone(&stop_entered);
        let stop_release = Arc::clone(&stop_release);
        tokio::spawn(async move {
            let source_transaction = runner.begin_source_transaction().await;
            let panicking = TestExtension::new("panicking-source-candidate", &[])
                .with_start(panic_start)
                .with_stop(move |ctx| async move {
                    assert_eq!(ctx.reason(), StopReason::StartupFailed);
                    stop_entered.notify_one();
                    stop_release.notified().await;
                    Ok(())
                })
                .arc();
            runner
                .prepare_source_generation(
                    source_transaction,
                    vec![source_start(
                        panicking,
                        "panicking-source-candidate",
                        "panicking-v1",
                    )],
                    None,
                )
                .await
                .map(|_| ())
        })
    };
    await_within(
        Duration::from_secs(1),
        stop_entered.notified(),
        "panicking candidate must enter StartupFailed cleanup",
    )
    .await;

    let mut replacement = {
        let runner = Arc::clone(&runner);
        let replacement_waiting = Arc::clone(&replacement_waiting);
        let replacement_started = Arc::clone(&replacement_started);
        tokio::spawn(async move {
            replacement_waiting.notify_one();
            let replacement_ext = TestExtension::new("panicking-source-candidate", &[])
                .with_start(move |_| async move {
                    replacement_started.store(true, Ordering::Release);
                    Ok(())
                })
                .arc();
            commit_source_generation(
                &runner,
                vec![source_start(
                    replacement_ext,
                    "panicking-source-candidate",
                    "replacement-v2",
                )],
            )
            .await
        })
    };
    await_within(
        Duration::from_secs(1),
        replacement_waiting.notified(),
        "replacement must attempt to acquire the source transaction",
    )
    .await;
    assert!(!replacement_started.load(Ordering::Acquire));

    stop_release.notify_one();
    let error = await_within(
        Duration::from_secs(1),
        failed_candidate,
        "panic rollback should finish",
    )
    .await
    .expect("candidate task should return a typed error")
    .expect_err("panicking candidate must fail");
    assert!(error.to_string().contains("start panicked"));
    await_within(
        Duration::from_secs(1),
        &mut replacement,
        "replacement should resume after rollback",
    )
    .await
    .expect("replacement task should not panic")
    .expect("replacement should publish");
    assert!(replacement_started.load(Ordering::Acquire));

    assert!(runner.shutdown().await.is_empty());
}

#[tokio::test]
async fn cancelled_shutdown_does_not_abandon_pending_retirement() {
    let stopped = Arc::new(AtomicUsize::new(0));
    let runner = Arc::new(ExtensionRunner::new(Duration::from_secs(1)));
    runner
        .register(generation_probe_extension(
            "v1",
            Arc::clone(&stopped),
            None,
            None,
        ))
        .await
        .unwrap();
    let active_view = runner.extension_view().await;
    assert!(
        runner
            .unregister("generation-probe", StopReason::Reload)
            .await
            .unwrap()
    );

    let mut first_shutdown = {
        let runner = Arc::clone(&runner);
        tokio::spawn(async move { runner.shutdown().await })
    };
    assert_pending(
        Duration::from_millis(50),
        &mut first_shutdown,
        "shutdown should wait for the active generation",
    )
    .await;
    first_shutdown.abort();
    assert!(first_shutdown.await.unwrap_err().is_cancelled());

    drop(active_view);
    assert!(
        await_within(
            Duration::from_secs(1),
            runner.shutdown(),
            "a later shutdown must recover the pending retirement",
        )
        .await
        .is_empty()
    );
    assert_eq!(stopped.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn retirement_tickets_isolate_reload_failures_by_generation() {
    let probe = |fail_stop: bool| {
        TestExtension::new("retirement-failure-probe", &[])
            .with_stop(move |_| async move {
                if fail_stop {
                    Err(ExtensionError::Internal("intentional stop failure".into()))
                } else {
                    Ok(())
                }
            })
            .arc()
    };

    let runner = ExtensionRunner::new(Duration::from_secs(1));
    assert!(runner.register(probe(true)).await.unwrap());
    let failed_retirement = runner
        .unregister_with_retirement("retirement-failure-probe", StopReason::Disabled)
        .await
        .unwrap()
        .expect("v1 should begin retirement");
    drop(failed_retirement);

    assert!(
        runner
            .register(probe(false))
            .await
            .expect("the replacement only waits for the retirement barrier")
    );
    let successful_retirement = runner
        .unregister_with_retirement("retirement-failure-probe", StopReason::Reload)
        .await
        .unwrap()
        .expect("v2 should begin retirement");
    successful_retirement
        .wait()
        .await
        .expect("v2 retirement must not consume v1's orphaned failure");

    assert!(
        runner
            .register(probe(false))
            .await
            .expect("v3 should start after v2 retirement")
    );

    let errors = runner.shutdown().await;
    assert_eq!(errors.len(), 1);
    assert!(errors[0].contains("intentional stop failure"));
}

#[cfg(unix)]
#[tokio::test]
async fn retirement_cleans_only_its_instance_resources_after_stop() {
    let workspace = tempfile::tempdir().unwrap();
    let stop_entered = Arc::new(Notify::new());
    let stop_release = Arc::new(Notify::new());
    let stopped = Arc::new(AtomicBool::new(false));
    let stop_entered_hook = Arc::clone(&stop_entered);
    let stop_release_hook = Arc::clone(&stop_release);
    let stopped_hook = Arc::clone(&stopped);
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner
        .register(
            TestExtension::new(
                "retirement-cleanup-probe",
                &[ExtensionCapability::ProcessSpawn],
            )
            .with_stop(move |ctx| async move {
                assert_eq!(ctx.reason(), StopReason::Disabled);
                stop_entered_hook.notify_one();
                stop_release_hook.notified().await;
                stopped_hook.store(true, Ordering::Release);
                Ok(())
            })
            .arc(),
        )
        .await
        .unwrap();
    let (instance_id, generation_gate) = {
        let extensions = runner.registry.extensions.read().await;
        (
            extensions[0].instance_id,
            extensions[0].generation_gate.clone(),
        )
    };
    let router = runner.host_router();
    let invoke_context = crate::host_router::InvokeContext {
        extension_id: "retirement-cleanup-probe".into(),
        extension_instance_id: instance_id,
        session_id: Some("retirement-cleanup-session".into()),
        working_dir: Some(workspace.path().to_string_lossy().into_owned()),
        declared_capabilities: vec![ExtensionCapability::ProcessSpawn],
        generation_gate,
        ..Default::default()
    };
    let mut inspection_context = invoke_context.clone();
    inspection_context.generation_gate = Default::default();
    let mut request = HostProcessStartRequest::new("/bin/sh");
    request.args = vec!["-c".into(), "sleep 30".into()];
    let started = router
        .invoke(
            "astrcode.process.start",
            serde_json::to_value(request).unwrap(),
            &invoke_context,
        )
        .await
        .unwrap();
    let started: HostProcessHandleOutput = serde_json::from_value(started).unwrap();
    let old_view = runner.turn_extension_view();

    assert!(
        runner
            .unregister("retirement-cleanup-probe", StopReason::Disabled)
            .await
            .unwrap()
    );
    assert_pending(
        Duration::from_millis(25),
        stop_entered.notified(),
        "retirement must keep the old instance active while its index is pinned",
    )
    .await;
    drop(old_view);
    await_within(
        Duration::from_secs(1),
        stop_entered.notified(),
        "retirement should stop the old instance once unpinned",
    )
    .await;
    let revoked = router
        .invoke("astrcode.process.list", json!({}), &invoke_context)
        .await
        .unwrap_err();
    assert_eq!(revoked.code_enum(), Some(WireErrorCode::HostNotReady));
    let listed = router
        .invoke("astrcode.process.list", json!({}), &inspection_context)
        .await
        .unwrap();
    let listed: HostProcessListOutput = serde_json::from_value(listed).unwrap();
    assert_eq!(listed.processes.len(), 1);
    assert_eq!(listed.processes[0].id, started.id);
    assert!(!stopped.load(Ordering::Acquire));

    stop_release.notify_one();
    assert!(runner.shutdown().await.is_empty());
    assert!(stopped.load(Ordering::Acquire));
    let listed = router
        .invoke("astrcode.process.list", json!({}), &inspection_context)
        .await
        .unwrap();
    let listed: HostProcessListOutput = serde_json::from_value(listed).unwrap();
    assert!(listed.processes.is_empty());
}

#[tokio::test]
async fn shutdown_stops_all_extensions_with_shutdown_reason() {
    let started = Arc::new(AtomicUsize::new(0));
    let stopped = Arc::new(AtomicUsize::new(0));
    let task_stopped = Arc::new(AtomicBool::new(false));
    let runner = ExtensionRunner::new(Duration::from_secs(1));

    runner
        .register(managed_task_extension(
            Arc::clone(&started),
            Arc::clone(&stopped),
            Arc::clone(&task_stopped),
            StopReason::Shutdown,
        ))
        .await
        .unwrap();

    let errors = runner.shutdown().await;
    assert!(errors.is_empty());
    assert_eq!(started.load(Ordering::SeqCst), 1);
    assert_eq!(stopped.load(Ordering::SeqCst), 1);
    assert!(task_stopped.load(Ordering::SeqCst));
    assert!(runner.registered_extension_ids().await.is_empty());
}

#[tokio::test]
async fn shutdown_is_terminal_and_idempotent() {
    let runner = ExtensionRunner::new(Duration::from_secs(1));

    assert!(runner.shutdown().await.is_empty());
    assert!(matches!(
        runner.register(state_probe_extension()).await,
        Err(ExtensionError::Internal(message))
            if message == "extension runner is shutting down"
    ));
    assert!(runner.shutdown().await.is_empty());
}

#[tokio::test]
async fn register_builds_attributed_startup_context() {
    let received = Arc::new(Mutex::new(None));
    let received_hook = Arc::clone(&received);
    let runner = ExtensionRunner::new(Duration::from_secs(1));

    runner
        .register_with_startup_working_dir(
            TestExtension::new("startup-directory", &[])
                .with_start(move |ctx| async move {
                    let config: serde_json::Value = ctx.config().deserialize()?;
                    *received_hook.lock().unwrap() = Some(StartupContextSnapshot {
                        extension_id: ctx.extension_id().to_owned(),
                        startup_working_dir: ctx.startup_working_dir().map(Path::to_path_buf),
                        global_data_dir: ctx.paths().global_data_dir().map(Path::to_path_buf),
                        session_context_available: ctx.paths().session_data_dir().is_ok(),
                        config_version: config["version"].as_u64(),
                        cancelled: ctx.cancellation().is_cancelled(),
                    });
                    Ok::<_, ExtensionError>(())
                })
                .arc(),
            Some("D:/workspace"),
        )
        .await
        .unwrap();

    assert_eq!(
        received.lock().unwrap().as_ref(),
        Some(&StartupContextSnapshot {
            extension_id: "startup-directory".into(),
            startup_working_dir: Some(PathBuf::from("D:/workspace")),
            global_data_dir: Some(
                astrcode_core::config::defaults::astrcode_dir()
                    .join("extension_data")
                    .join("startup-directory")
            ),
            session_context_available: false,
            config_version: None,
            cancelled: false,
        })
    );
}

#[tokio::test]
async fn candidate_start_cannot_emit_host_events_before_publication() {
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    runner.bind_startup_event_channel(event_tx);

    let error = runner
        .register(
            TestExtension::new("startup-event", &[ExtensionCapability::EmitCustomEvents])
                .with_register(|reg| {
                    reg.declare_custom_event(custom_event("startup_ready").build());
                })
                .with_start(|ctx| async move {
                    ctx.events()
                        .emit("startup_ready", &json!({"ready": true}))
                        .await
                        .map(|_| ())
                        .map_err(|error| ExtensionError::Internal(error.to_string()))
                })
                .arc(),
        )
        .await
        .expect_err("candidate startup must not publish Host side effects");
    assert!(error.to_string().contains("generation is not active"));
    assert!(event_rx.try_recv().is_err());
    assert!(runner.registered_extension_ids().await.is_empty());
    assert!(runner.shutdown().await.is_empty());
}

#[tokio::test]
async fn extension_tool_receives_session_state_by_default() {
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner.register(state_probe_extension()).await.unwrap();
    let tool = first_tool(&runner).await;
    let ctx = tool_exec_ctx(
        HostResource::Session,
        ToolCapabilities {
            paths: astrcode_core::tool::ToolSessionPaths {
                store_dir: Some("D:/session".into()),
            },
            ..Default::default()
        },
    );

    let result = tool.execute(json!({}), &ctx).await.unwrap();
    assert_eq!(result.content, "true");
}

#[tokio::test]
async fn extension_execution_policy_times_out_in_process_execution() {
    let runner = ExtensionRunner::new(Duration::from_secs(30));
    runner
        .register(
            TestExtension::new("timeout-probe", &[])
                .with_register(|reg| {
                    reg.tool(
                        ExtensionToolDefinition::from_definition(simple_tool_def("timeoutProbe"))
                            .with_execution_policy(ToolExecutionPolicy {
                                timeout: Some(Duration::from_millis(50)),
                                ..ToolExecutionPolicy::SEQUENTIAL
                            }),
                        tool_handler(ToolPlan::host(HostResource::Session), |_| {
                            std::future::pending()
                        }),
                    );
                })
                .arc(),
        )
        .await
        .unwrap();
    let tool = first_tool(&runner).await;
    let ctx = tool_exec_ctx(HostResource::Session, ToolCapabilities::default());

    let result = tool.execute(json!({}), &ctx).await.unwrap();
    assert!(result.is_error);
    assert!(
        result.content.contains("timed out after 50ms"),
        "{}",
        result.content
    );
    assert_eq!(result.metadata.get("timeoutMs"), Some(&json!(50)));
}

#[tokio::test]
async fn extension_tool_call_context_expires_after_handler_completion() {
    #[derive(Deserialize)]
    struct CallScopeProbeArguments {
        fail: bool,
    }

    let session_store = tempfile::tempdir().unwrap();
    let events_sent = Arc::new(AtomicUsize::new(0));
    let retained = Arc::new(Mutex::new(None));
    let retained_hook = Arc::clone(&retained);
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner
        .register(
            TestExtension::new("call-scope-probe", &[ExtensionCapability::EmitCustomEvents])
                .with_register(move |reg| {
                    reg.declare_custom_event(
                        custom_event("call_scope_probe")
                            .delivery(CustomEventDelivery::SessionLive)
                            .build(),
                    );
                    reg.tool(
                        simple_tool_def("callScopeProbe"),
                        tool_handler(ToolPlan::host(HostResource::Session), move |ctx| {
                            let retained = Arc::clone(&retained_hook);
                            async move {
                                let arguments = ctx.arguments::<CallScopeProbeArguments>()?;
                                *retained.lock().unwrap() = Some(ctx);
                                if arguments.fail {
                                    Err(ExtensionError::Internal("injected handler failure".into()))
                                } else {
                                    Ok(ToolExecutionResult::from(ToolResult::text(
                                        "ok".into(),
                                        false,
                                        Default::default(),
                                    )))
                                }
                            }
                        }),
                    );
                })
                .arc(),
        )
        .await
        .unwrap();
    let tool = first_tool(&runner).await;
    let event_tx = EventSender::new({
        let events_sent = Arc::clone(&events_sent);
        move |_| {
            events_sent.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    });
    let mut ctx = tool_exec_ctx(
        HostResource::Session,
        ToolCapabilities {
            paths: astrcode_core::tool::ToolSessionPaths {
                store_dir: Some(session_store.path().to_path_buf()),
            },
            ..Default::default()
        },
    );
    ctx.scope.event_tx = Some(event_tx);

    for fail in [false, true] {
        tool.execute(json!({"fail": fail}), &ctx).await.unwrap();
        let retained_context = retained.lock().unwrap().take().unwrap();
        assert!(
            retained_context.cancellation().is_cancelled(),
            "call context must expire after handler completion (fail={fail})"
        );
        let host_error = retained_context
            .host()
            .session_state()
            .unwrap()
            .read(HostSessionStateReadRequest {
                key: "retained".into(),
            })
            .await
            .unwrap_err();
        assert_eq!(host_error.code_enum(), Some(WireErrorCode::Cancelled));
        let event_error = retained_context
            .events()
            .emit("call_scope_probe", &json!({"fail": fail}))
            .await
            .unwrap_err();
        assert!(event_error.to_string().contains("no longer active"));
    }
    assert_eq!(events_sent.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn timed_out_discovery_returns_partial_catalog_with_static_tools() {
    let runner = ExtensionRunner::new(Duration::from_millis(5));
    runner.register(state_probe_extension()).await.unwrap();
    runner
        .register(
            TestExtension::new("slow-discovery", &[])
                .with_register(|reg| {
                    reg.tool_discovery(tool_discovery_handler(|_| std::future::pending()));
                })
                .arc(),
        )
        .await
        .unwrap();

    let view = runner.extension_view().await;
    let scope = ToolCatalogScope {
        working_dir: "D:/workspace".into(),
        mode: ToolCatalogMode::RegisteredOnly,
    };
    let registered = view.tool_catalog(&scope).await.unwrap();
    assert_eq!(registered.completeness, ToolCatalogCompleteness::Complete);
    assert!(registered.diagnostics.is_empty());
    assert!(
        registered
            .tools
            .iter()
            .any(|tool| tool.definition().name == "stateProbe")
    );

    let snapshot = runner.tool_catalog_snapshot_typed("D:/workspace").await;

    assert_eq!(snapshot.completeness, ToolCatalogCompleteness::Partial);
    assert!(
        snapshot
            .tools
            .iter()
            .any(|tool| tool.definition().name == "stateProbe")
    );
    assert_eq!(snapshot.diagnostics.len(), 1);
    assert_eq!(snapshot.diagnostics[0].source, "slow-discovery");
}

#[tokio::test]
async fn extension_tool_receives_model_only_when_declared() {
    for (model_allowed, session_control_allowed, expected) in [
        (false, false, "false"),
        (true, false, "true"),
        (false, true, "false"),
    ] {
        let runner = ExtensionRunner::new(Duration::from_secs(1));
        runner
            .register(model_probe_extension(
                model_allowed,
                session_control_allowed,
            ))
            .await
            .unwrap();
        let tool = first_tool(&runner).await;
        let ctx = tool_exec_ctx(
            HostResource::Model,
            ToolCapabilities {
                models: astrcode_core::tool::ToolModelAccess {
                    model_id: Some("session-model".into()),
                },
                ..Default::default()
            },
        );

        let result = tool.execute(json!({}), &ctx).await.unwrap();
        assert_eq!(result.content, expected);
    }
}

#[tokio::test]
async fn targeted_pre_tool_hook_only_runs_for_matching_tool() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_hook = Arc::clone(&calls);
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner
        .register(
            TestExtension::new("targeted-pre-hook", &[ExtensionCapability::ToolIntercept])
                .with_register(move |reg| {
                    reg.on_pre_tool_use_for(
                        ToolHookTarget::names(["targetTool"]),
                        0,
                        pre_tool_handler(move |_| {
                            calls_hook.fetch_add(1, Ordering::SeqCst);
                            async {
                                Ok(PreToolUseResult::Ask {
                                    prompt: "approve target".into(),
                                    rule_key: Some("dangerous".into()),
                                })
                            }
                        }),
                    );
                })
                .arc(),
        )
        .await
        .unwrap();

    let hooks = runner.turn_hooks().await;
    hooks
        .emit_pre_tool_use(pre_tool_use_ctx("otherTool", json!({})))
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let result = hooks
        .emit_pre_tool_use(pre_tool_use_ctx("targetTool", json!({})))
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(matches!(
        result,
        PreToolUseAdmission::Ask { requirements }
            if requirements[0].rule_key.as_deref()
                == Some("extension:targeted-pre-hook:dangerous")
    ));

    let diagnostics = runner.diagnostics_snapshot();
    let hook_diagnostics = diagnostics.get("targeted-pre-hook").unwrap();
    assert_eq!(hook_diagnostics.hook_calls, 1);
    assert_eq!(hook_diagnostics.last_hook.as_deref(), Some("pre_tool_use"));
}

#[tokio::test]
async fn pre_tool_use_transforms_then_composes_admission_on_final_input() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let make_transform =
        |id: &'static str, priority: i32, field: &'static str, value: serde_json::Value| {
            let observed = Arc::clone(&observed);
            TestExtension::new(id, &[ExtensionCapability::ToolIntercept])
                .with_register(move |reg| {
                    reg.on_tool_input_transform(
                        priority,
                        tool_input_transform_handler(move |ctx| {
                            observed
                                .lock()
                                .unwrap()
                                .push((id, ctx.tool_input().clone()));
                            let mut transformed = ctx.tool_input().clone();
                            transformed
                                .as_object_mut()
                                .unwrap()
                                .insert(field.into(), value.clone());
                            async move {
                                Ok(ToolInputTransformResult::Replace {
                                    tool_input: transformed,
                                })
                            }
                        }),
                    );
                })
                .arc()
        };
    let make_admission = |id: &'static str, priority: i32, decision: PreToolUseResult| {
        let observed = Arc::clone(&observed);
        TestExtension::new(id, &[ExtensionCapability::ToolIntercept])
            .with_register(move |reg| {
                reg.on_pre_tool_use(
                    priority,
                    pre_tool_handler(move |ctx| {
                        observed
                            .lock()
                            .unwrap()
                            .push((id, ctx.tool_input().clone()));
                        let decision = decision.clone();
                        async move { Ok(decision) }
                    }),
                );
            })
            .arc()
    };

    let runner = ExtensionRunner::new(Duration::from_secs(1));
    for extension in [
        make_transform("transform-first", 100, "first", json!(true)),
        make_transform("transform-second", 0, "second", json!(2)),
        make_admission(
            "ask-first",
            100,
            PreToolUseResult::Ask {
                prompt: "first approval".into(),
                rule_key: Some("first".into()),
            },
        ),
        make_admission(
            "ask-second",
            50,
            PreToolUseResult::Ask {
                prompt: "second approval".into(),
                rule_key: Some("second".into()),
            },
        ),
        make_admission(
            "block-last",
            0,
            PreToolUseResult::Block {
                reason: "blocked after asks".into(),
            },
        ),
    ] {
        runner.register(extension).await.unwrap();
    }

    let hooks = runner.turn_hooks().await;
    let final_input = hooks
        .transform_tool_input(pre_tool_use_ctx("probe", json!({"raw": true})))
        .await
        .unwrap();
    assert_eq!(
        final_input,
        json!({"raw": true, "first": true, "second": 2})
    );
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        &[
            ("transform-first", json!({"raw": true})),
            ("transform-second", json!({"raw": true, "first": true})),
        ]
    );

    observed.lock().unwrap().clear();
    let blocked = hooks
        .emit_pre_tool_use(pre_tool_use_ctx("probe", final_input.clone()))
        .await
        .unwrap();
    assert_eq!(
        blocked,
        PreToolUseAdmission::Block {
            reason: "blocked after asks".into()
        }
    );
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        &[
            ("ask-first", final_input.clone()),
            ("ask-second", final_input.clone()),
            ("block-last", final_input.clone()),
        ]
    );

    assert!(
        runner
            .unregister("block-last", StopReason::Disabled)
            .await
            .unwrap()
    );
    observed.lock().unwrap().clear();
    let admission = runner
        .turn_hooks()
        .await
        .emit_pre_tool_use(pre_tool_use_ctx("probe", final_input.clone()))
        .await
        .unwrap();
    assert_eq!(
        admission,
        PreToolUseAdmission::Ask {
            requirements: vec![
                astrcode_extension_sdk::extension::PreToolUseRequirement {
                    prompt: "first approval".into(),
                    rule_key: Some("extension:ask-first:first".into()),
                },
                astrcode_extension_sdk::extension::PreToolUseRequirement {
                    prompt: "second approval".into(),
                    rule_key: Some("extension:ask-second:second".into()),
                },
            ]
        }
    );
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        &[
            ("ask-first", final_input.clone()),
            ("ask-second", final_input),
        ]
    );
}

#[tokio::test]
async fn diagnostics_records_register_and_start_failure_states() {
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    let err = runner
        .register(
            TestExtension::new("start-failing", &[])
                .with_start(|_| async {
                    Err(ExtensionError::Internal(
                        "startup dependency missing".into(),
                    ))
                })
                .arc(),
        )
        .await;
    assert!(err.is_err());

    let diagnostics = runner.diagnostics_snapshot();
    let diagnostics = diagnostics.get("start-failing").unwrap();
    assert_eq!(
        diagnostics.register.status,
        super::ExtensionStageStatus::Succeeded
    );
    assert_eq!(
        diagnostics.start.status,
        super::ExtensionStageStatus::Failed
    );
    assert!(
        diagnostics
            .start
            .error
            .as_deref()
            .is_some_and(|error| error.contains("startup dependency missing"))
    );
}

#[tokio::test]
async fn recorded_hook_tracks_error_and_timeout() {
    let runner = ExtensionRunner::new(Duration::from_millis(10));
    runner.register(state_probe_extension()).await.unwrap();
    let view = runner.extension_view().await;

    assert!(
        view.run_recorded_hook::<()>(
            "state-probe",
            "pre_tool_use",
            tokio_util::sync::CancellationToken::new(),
            async { Err(ExtensionError::Internal("injected failure".into())) },
        )
        .await
        .is_err()
    );
    assert!(matches!(
        view.run_recorded_hook(
            "state-probe",
            "pre_tool_use",
            tokio_util::sync::CancellationToken::new(),
            std::future::pending::<Result<(), ExtensionError>>(),
        )
        .await,
        Err(ExtensionError::Timeout(10))
    ));

    let diagnostics = runner.diagnostics_snapshot();
    let diagnostics = diagnostics.get("state-probe").unwrap();
    assert_eq!(diagnostics.hook_calls, 2);
    assert_eq!(diagnostics.hook_timeouts, 1);
    assert!(
        diagnostics
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("timed out"))
    );
}

#[tokio::test]
async fn operation_timeout_bounds_advisory_hooks_and_stop() {
    let runner = ExtensionRunner::new(Duration::from_millis(10));
    runner
        .register(
            TestExtension::new("operation-timeout", &[ExtensionCapability::ProviderRequest])
                .with_register(|reg| {
                    reg.on_after_provider_response(
                        0,
                        after_provider_handler(|_| std::future::pending()),
                    );
                })
                .with_stop(|_| std::future::pending())
                .arc(),
        )
        .await
        .unwrap();

    runner
        .turn_hooks()
        .await
        .notify_after_provider_response(HookInput::new(
            runtime_hook_call(),
            ProviderPayload::new(ProviderRequestId::new("operation-timeout"), Vec::new()),
        ))
        .await
        .unwrap();

    let diagnostics = runner.diagnostics_snapshot();
    let diagnostics = diagnostics.get("operation-timeout").unwrap();
    assert_eq!(diagnostics.hook_calls, 1);
    assert_eq!(diagnostics.hook_timeouts, 1);

    assert!(
        runner
            .unregister("operation-timeout", StopReason::Disabled)
            .await
            .unwrap()
    );
    let errors = runner.shutdown().await;
    assert_eq!(errors.len(), 1);
    assert!(errors[0].contains("timed out after 10ms"));
    assert!(runner.registered_extension_ids().await.is_empty());
}

#[tokio::test]
async fn startup_timeout_drops_suspended_tasks_and_rolls_back_partial_start() {
    let task_started = Arc::new(AtomicBool::new(false));
    let stop_reason = Arc::new(Mutex::new(None));
    let task_started_hook = Arc::clone(&task_started);
    let stop_reason_hook = Arc::clone(&stop_reason);
    let runner = ExtensionRunner::new(Duration::from_millis(20));

    let error = runner
        .register(
            TestExtension::new("startup-timeout", &[])
                .with_start(move |ctx| async move {
                    let shutdown = ctx.cancellation().clone();
                    ctx.tasks().spawn("startup-task", async move {
                        task_started_hook.store(true, Ordering::SeqCst);
                        shutdown.cancelled().await;
                    });
                    std::future::pending::<Result<(), ExtensionError>>().await
                })
                .with_stop(move |ctx| async move {
                    *stop_reason_hook.lock().unwrap() = Some(ctx.reason());
                    Ok(())
                })
                .arc(),
        )
        .await
        .unwrap_err();

    assert!(matches!(error, ExtensionError::Timeout(20)));
    assert!(!task_started.load(Ordering::SeqCst));
    assert_eq!(
        *stop_reason.lock().unwrap(),
        Some(StopReason::StartupFailed)
    );
    assert!(runner.registered_extension_ids().await.is_empty());
}

#[tokio::test]
async fn provider_response_hook_observes_without_blocking() {
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner
        .register(
            TestExtension::new(
                "provider-response-observer",
                &[ExtensionCapability::ProviderRequest],
            )
            .with_register(|reg| {
                reg.on_after_provider_response(
                    0,
                    after_provider_handler(|_| async {
                        Err(ExtensionError::Internal(
                            "response observers cannot block".into(),
                        ))
                    }),
                );
            })
            .arc(),
        )
        .await
        .unwrap();

    runner
        .turn_hooks()
        .await
        .notify_after_provider_response(HookInput::new(
            runtime_hook_call(),
            ProviderPayload::new(ProviderRequestId::new("provider-response"), Vec::new()),
        ))
        .await
        .unwrap();

    let diagnostics = runner.diagnostics_snapshot();
    let diagnostics = diagnostics.get("provider-response-observer").unwrap();
    assert_eq!(diagnostics.hook_calls, 1);
    assert_eq!(
        diagnostics.last_hook.as_deref(),
        Some("after_provider_response")
    );
}

#[tokio::test]
async fn continue_after_stop_limited_options_stop_after_configured_continuations() {
    let default_calls = Arc::new(AtomicUsize::new(0));
    let default_runner = ExtensionRunner::new(Duration::from_secs(1));
    default_runner
        .register(continue_after_stop_extension(
            "default-continue",
            ContinueAfterStopOptions::default(),
            Arc::clone(&default_calls),
        ))
        .await
        .unwrap();

    let unlimited = default_runner
        .turn_hooks()
        .await
        .emit_continue_after_stop(continue_after_stop_ctx(100))
        .await
        .unwrap();
    assert_eq!(unlimited, ContinueAfterStopResult::ContinueOneStep);
    assert_eq!(default_calls.load(Ordering::SeqCst), 1);

    let calls = Arc::new(AtomicUsize::new(0));
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner
        .register(continue_after_stop_extension(
            "limited-continue",
            ContinueAfterStopOptions::limited(3),
            Arc::clone(&calls),
        ))
        .await
        .unwrap();

    let hooks = runner.turn_hooks().await;
    let allowed = hooks
        .emit_continue_after_stop(continue_after_stop_ctx(2))
        .await
        .unwrap();
    assert_eq!(allowed, ContinueAfterStopResult::ContinueOneStep);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let blocked = hooks
        .emit_continue_after_stop(continue_after_stop_ctx(3))
        .await
        .unwrap();
    assert_eq!(blocked, ContinueAfterStopResult::EndTurn);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn user_message_envelope_folds_text_by_priority() {
    let replace_calls = Arc::new(AtomicUsize::new(0));
    let a_append_calls = Arc::new(AtomicUsize::new(0));
    let z_append_calls = Arc::new(AtomicUsize::new(0));
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    for ext in [
        user_message_envelope_extension(
            "replace-envelope",
            10,
            UserMessageEnvelopeResult::ReplaceText {
                text: "rewritten".into(),
            },
            Arc::clone(&replace_calls),
        ),
        user_message_envelope_extension(
            "z-append-envelope",
            0,
            UserMessageEnvelopeResult::AppendText {
                text: "z-tail".into(),
            },
            Arc::clone(&z_append_calls),
        ),
        user_message_envelope_extension(
            "a-append-envelope",
            0,
            UserMessageEnvelopeResult::AppendText {
                text: "a-tail".into(),
            },
            Arc::clone(&a_append_calls),
        ),
    ] {
        runner.register(ext).await.unwrap();
    }

    let result = runner
        .turn_hooks()
        .await
        .emit_user_message_envelope(user_message_envelope_ctx("original"))
        .await
        .unwrap();

    assert_eq!(
        result,
        UserMessageEnvelopeResult::ReplaceText {
            text: "rewritten\n\na-tail\n\nz-tail".into()
        }
    );
    assert_eq!(replace_calls.load(Ordering::SeqCst), 1);
    assert_eq!(a_append_calls.load(Ordering::SeqCst), 1);
    assert_eq!(z_append_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn user_message_envelope_block_short_circuits_later_handlers() {
    let block_calls = Arc::new(AtomicUsize::new(0));
    let append_calls = Arc::new(AtomicUsize::new(0));
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    for ext in [
        user_message_envelope_extension(
            "block-envelope",
            10,
            UserMessageEnvelopeResult::Block {
                reason: "blocked".into(),
            },
            Arc::clone(&block_calls),
        ),
        user_message_envelope_extension(
            "append-after-block",
            0,
            UserMessageEnvelopeResult::AppendText {
                text: "unreachable".into(),
            },
            Arc::clone(&append_calls),
        ),
    ] {
        runner.register(ext).await.unwrap();
    }

    let result = runner
        .turn_hooks()
        .await
        .emit_user_message_envelope(user_message_envelope_ctx("original"))
        .await
        .unwrap();

    assert_eq!(
        result,
        UserMessageEnvelopeResult::Block {
            reason: "blocked".into()
        }
    );
    assert_eq!(block_calls.load(Ordering::SeqCst), 1);
    assert_eq!(append_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn registry_snapshot_exposes_registered_extension_declarations() {
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner.register(state_probe_extension()).await.unwrap();

    let declaration = await_within(
        Duration::from_secs(1),
        async {
            loop {
                let snapshot = runner.registry_snapshot().await;
                let declaration = snapshot
                    .extensions
                    .into_iter()
                    .find(|extension| extension.id == "state-probe")
                    .unwrap();
                if declaration.runtime_state == ExtensionRuntimeState::Ready {
                    break declaration;
                }
                tokio::task::yield_now().await;
            }
        },
        "extension should reach Ready state",
    )
    .await;

    assert!(declaration.capabilities.is_empty());
    assert_eq!(declaration.runtime_state, ExtensionRuntimeState::Ready);
    assert!(declaration.generation > 0);
    assert_eq!(declaration.tools.len(), 1);
    assert_eq!(declaration.tools[0].name, "stateProbe");
    assert!(!declaration.dynamic_tools);
}

#[tokio::test]
async fn command_resolution_uses_declared_priority_then_extension_id() {
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    for ext in [
        command_probe_extension("astrcode-skill", "demo", 100, false),
        command_probe_extension("normal-low", "demo", 1, false),
        command_probe_extension("normal-high", "demo", 5, false),
    ] {
        runner.register(ext).await.unwrap();
    }

    let resolved = runner.resolve_commands_for_typed(".").await;
    let demo = resolved
        .iter()
        .find(|command| command.command.name == "demo")
        .expect("demo command");

    assert_eq!(demo.extension_id, "astrcode-skill");
    assert_eq!(demo.shadowed.len(), 2);
    assert!(
        demo.shadowed
            .iter()
            .any(|command| command.extension_id == "normal-high" && command.priority == 5)
    );
}

#[tokio::test]
async fn command_completion_dispatches_to_resolved_handler() {
    let mut invalid = Registrar::new();
    invalid.command(
        SlashCommand {
            name: "missing-completion".into(),
            description: "invalid declaration probe".into(),
            args_schema: None,
            requires_idle: false,
            argument_completions: true,
            priority: 0,
            availability: CommandAvailability::AllTransports,
        },
        Arc::new(ExecuteOnlyCommandProbe),
    );
    let invalid = invalid.finish(extension_manifest("missing-completion", &[]));
    assert!(matches!(
        invalid,
        Err(error) if error.to_string().contains("handler does not support")
    ));

    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner
        .register(command_probe_extension("complete-low", "pick", 0, true))
        .await
        .unwrap();
    runner
        .register(command_probe_extension("complete-high", "pick", 10, true))
        .await
        .unwrap();

    let runtime = command_ctx();
    let resolved = runner
        .resolve_commands_for_typed(&runtime.working_dir().to_string_lossy())
        .await
        .into_iter()
        .find(|resolved| resolved.command.name == "pick")
        .expect("pick command");
    let completions = runner
        .complete_resolved_command_typed(&resolved, "de", 2, &runtime)
        .await
        .unwrap();

    assert_eq!(completions.items.len(), 1);
    assert_eq!(completions.items[0].label, "complete-high:de:2");
    assert_eq!(completions.items[0].insert_text, "complete-high");
    let expected_session_data = PathBuf::from("/tmp/session-store")
        .join("extension_data")
        .join("complete-high");
    assert_eq!(
        completions.items[0].detail.as_deref(),
        Some(
            format!(
                "complete-high:session:pick:.:mock:{}",
                expected_session_data.display()
            )
            .as_str()
        )
    );
}

#[tokio::test]
async fn cached_command_does_not_block_retirement_and_becomes_unavailable() {
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner
        .register(command_probe_extension(
            "retired-command",
            "retire",
            0,
            false,
        ))
        .await
        .unwrap();
    let command = runner
        .resolve_commands_for_typed(".")
        .await
        .into_iter()
        .find(|command| command.command.name == "retire")
        .unwrap();

    assert!(
        runner
            .unregister("retired-command", StopReason::Disabled)
            .await
            .unwrap()
    );
    assert!(
        await_within(
            Duration::from_secs(1),
            runner.shutdown(),
            "cached command must not retain the retired generation",
        )
        .await
        .is_empty()
    );
    assert!(matches!(
        runner
            .invoke_resolved_command_typed(&command, "", &command_ctx())
            .await,
        Err(ExtensionError::NotFound(message))
            if message.contains("generation is no longer available")
    ));
}

#[tokio::test]
async fn extension_tools_plan_the_resource_domain_their_handler_uses() {
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner
        .register(model_probe_extension(false, true))
        .await
        .unwrap();
    let model_tool = first_tool(&runner).await;
    let planning = ToolPlanningContext::new(
        SessionId::new("session"),
        "D:/workspace",
        Some("call-model".into()),
    );
    assert_eq!(
        model_tool.plan(&json!({}), &planning).await.unwrap(),
        ToolPlan::host(HostResource::Model)
    );

    runner.register(state_probe_extension()).await.unwrap();
    let state_tool = find_tool(&runner, "stateProbe").await;
    assert_eq!(
        state_tool.plan(&json!({}), &planning).await.unwrap(),
        ToolPlan::host(HostResource::Session)
    );
}

#[tokio::test]
async fn public_http_route_dispatches_with_path_params() {
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner
        .register(http_probe_extension(
            "public-http",
            &[ExtensionCapability::PublicHttp],
            ExtensionHttpRoute::public(ExtensionHttpMethod::Post, "/future-tasks/{jobId}"),
        ))
        .await
        .expect("register public route");

    let result = runner
        .dispatch_public_http_route(
            ExtensionHttpRequest {
                method: ExtensionHttpMethod::Post,
                path: "/future-tasks/job-1".into(),
                path_params: Default::default(),
                query: Some("run=true".into()),
                body: serde_json::Value::Null,
            },
            br#"{"name":"probe"}"#,
        )
        .await
        .expect("dispatch route");

    let ExtensionHttpDispatchResult::Response(response) = result else {
        panic!("expected response");
    };
    assert_eq!(response.status, 201);
    assert_eq!(response.body["extensionId"], "public-http");
    assert_eq!(response.body["routePath"], "/future-tasks/{jobId}");
    assert_eq!(response.body["requestPath"], "/future-tasks/job-1");
    assert_eq!(response.body["pathParams"]["jobId"], "job-1");
    assert_eq!(response.body["query"], "run=true");
    assert_eq!(response.body["bodyName"], "probe");

    let error = runner
        .dispatch_public_http_route(
            ExtensionHttpRequest::new(ExtensionHttpMethod::Post, "/future-tasks/job-2"),
            br#"{"unexpected":true}"#,
        )
        .await
        .expect_err("typed body validation should return a structured input error");
    assert!(matches!(
        error,
        ExtensionError::InvalidInput { code, hint: Some(_), .. }
            if code == WireErrorCode::InvalidInput.as_str()
    ));

    let error = runner
        .dispatch_public_http_route(
            ExtensionHttpRequest::new(ExtensionHttpMethod::Post, "/future-tasks/job-3")
                .query("invalid-status"),
            &[],
        )
        .await
        .expect_err("in-process handlers must not bypass response status validation");
    assert!(matches!(
        error,
        ExtensionError::Internal(message)
            if message.contains("invalid HTTP status 99")
    ));
}

#[tokio::test]
async fn extension_http_uses_the_callers_pinned_generation_while_external_http_uses_current() {
    let runner = Arc::new(ExtensionRunner::new(Duration::from_secs(1)));
    runner.bind_host_router(build_host_router_with_public_http_dispatcher(
        HostBackends::default(),
        runner.clone(),
    ));
    let startup_host = Arc::new(Mutex::new(None));
    let caller_startup_host = Arc::clone(&startup_host);
    let caller_hook_host = Arc::clone(&startup_host);
    let caller = TestExtension::new(
        "generation-http-caller",
        &[
            ExtensionCapability::ToolIntercept,
            ExtensionCapability::PublicHttpDispatch,
        ],
    )
    .with_register(move |reg| {
        reg.on_pre_tool_use(
            0,
            pre_tool_handler(move |ctx| {
                let startup_host = Arc::clone(&caller_hook_host);
                async move {
                    let startup_host = startup_host.lock().unwrap().clone().ok_or_else(|| {
                        ExtensionError::Internal("startup host was not captured".into())
                    })?;
                    let handler_label = generation_http_label(ctx.host()).await?;
                    let startup_label = generation_http_label(&startup_host).await?;
                    Ok::<_, ExtensionError>(PreToolUseResult::Ask {
                        prompt: format!("{handler_label}/{startup_label}"),
                        rule_key: None,
                    })
                }
            }),
        );
    })
    .with_start(move |ctx| async move {
        *caller_startup_host.lock().unwrap() = Some(ctx.host().clone());
        Ok(())
    })
    .arc();
    let make_target = |label: &'static str| {
        TestExtension::new("generation-http-target", &[ExtensionCapability::PublicHttp])
            .with_register(move |reg| {
                reg.http_route(
                    ExtensionHttpRoute::public(ExtensionHttpMethod::Get, "/generation"),
                    http_handler(move |_| async move {
                        Ok(ExtensionHttpResponse::json(
                            200,
                            json!({ "generation": label }),
                        ))
                    }),
                );
            })
            .arc()
    };

    commit_source_generation(
        &runner,
        vec![
            source_start(caller, "generation-http-caller", "caller-v1"),
            source_start(make_target("v1"), "generation-http-target", "target-v1"),
        ],
    )
    .await
    .unwrap();
    let version_one_view = runner.extension_view().await;
    let version_one_generation = version_one_view.generation();

    let source_transaction = runner.begin_source_transaction().await;
    let publication_probe = Arc::clone(&runner);
    runner
        .prepare_source_generation(
            source_transaction,
            vec![
                SourceGenerationEntry::Retain(RegisteredSourceExtension {
                    id: "generation-http-caller".into(),
                    key: "generation-http-caller".into(),
                    fingerprint: "caller-v1".into(),
                }),
                source_start(make_target("v2"), "generation-http-target", "target-v2"),
            ],
            None,
        )
        .await
        .unwrap()
        .commit_with(move |_| {
            assert_eq!(
                publication_probe.turn_extension_view().generation(),
                version_one_generation,
                "synchronous observers must not see the candidate before activation"
            );
        })
        .await;

    let old_turn_admission = version_one_view
        .emit_pre_tool_use(pre_tool_use_ctx("probe", json!({})))
        .await
        .unwrap();
    let PreToolUseAdmission::Ask { requirements } = old_turn_admission else {
        panic!("the caller should return its target generation");
    };
    assert_eq!(requirements.len(), 1);
    assert_eq!(requirements[0].prompt, "v1/v2");

    let external = runner
        .dispatch_public_http_route(
            ExtensionHttpRequest::new(ExtensionHttpMethod::Get, "/generation"),
            &[],
        )
        .await
        .unwrap();
    let ExtensionHttpDispatchResult::Response(response) = external else {
        panic!("the current external route should be available");
    };
    assert_eq!(response.body["generation"], "v2");

    drop(version_one_view);
    let retained_startup_host = startup_host.lock().unwrap().clone().unwrap();
    assert_eq!(
        generation_http_label(&retained_startup_host).await.unwrap(),
        "v2"
    );
    assert!(runner.shutdown().await.is_empty());
}

#[tokio::test]
async fn authenticated_http_routes_are_capability_checked_and_extension_scoped() {
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    let missing_capability = runner
        .register(http_probe_extension(
            "missing-authenticated-http",
            &[],
            ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/status"),
        ))
        .await
        .expect_err("authenticated route must declare its capability");
    assert!(matches!(
        missing_capability,
        ExtensionError::MissingCapability {
            capability: ExtensionCapability::AuthenticatedHttp,
            ..
        }
    ));

    for id in ["authenticated-one", "authenticated-two"] {
        runner
            .register(http_probe_extension(
                id,
                &[ExtensionCapability::AuthenticatedHttp],
                ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/items/{id}"),
            ))
            .await
            .expect("same authenticated path is isolated by extension id");
    }

    let request = ExtensionHttpRequest::new(ExtensionHttpMethod::Get, "/items/item-1");
    let result = runner
        .dispatch_authenticated_http_route("authenticated-two", None, request.clone(), &[])
        .await
        .expect("dispatch authenticated route");
    let ExtensionHttpDispatchResult::Response(response) = result else {
        panic!("expected authenticated response");
    };
    assert_eq!(response.body["pathParams"]["id"], "item-1");

    assert!(matches!(
        runner
            .dispatch_public_http_route(request, &[])
            .await
            .expect("public lookup"),
        ExtensionHttpDispatchResult::NotFound
    ));
}

#[tokio::test]
async fn conflicting_public_routes_are_rejected() {
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner
        .register(http_probe_extension(
            "public-one",
            &[ExtensionCapability::PublicHttp],
            ExtensionHttpRoute::public(ExtensionHttpMethod::Get, "/items/{id}"),
        ))
        .await
        .expect("register first route");

    let error = runner
        .register(http_probe_extension(
            "public-two",
            &[ExtensionCapability::PublicHttp],
            ExtensionHttpRoute::public(ExtensionHttpMethod::Get, "/items/{name}"),
        ))
        .await
        .expect_err("overlapping public route must fail");

    assert!(error.to_string().contains("conflicts"));
}

#[tokio::test]
async fn builder_bindings_are_released_on_shutdown_and_provider_ack_validates_handler_type() {
    use astrcode_core::tool::{
        CreateRootSessionRequest, CreateSessionRequest, SessionAccess, SessionApiError,
        SessionDeliveryOutcome, SessionHandle, SessionOperations, SessionStatus, SubmitTurnRequest,
        SubmitTurnResult,
    };

    struct NoopSessionOps;

    #[async_trait::async_trait]
    impl SessionOperations for NoopSessionOps {
        async fn create_root_session(
            &self,
            _request: CreateRootSessionRequest,
        ) -> Result<SessionHandle, SessionApiError> {
            Err(SessionApiError::Unsupported("noop".into()))
        }

        async fn create_session(
            &self,
            _parent_session_id: &str,
            _request: CreateSessionRequest,
        ) -> Result<SessionHandle, SessionApiError> {
            Err(SessionApiError::Unsupported("noop".into()))
        }

        async fn inject_message(
            &self,
            _access: SessionAccess<'_>,
            _content: String,
        ) -> Result<SessionDeliveryOutcome, SessionApiError> {
            Err(SessionApiError::Unsupported("noop".into()))
        }

        async fn submit_turn(
            &self,
            _request: SubmitTurnRequest,
        ) -> Result<SubmitTurnResult, SessionApiError> {
            Err(SessionApiError::Unsupported("noop".into()))
        }

        async fn query_session(
            &self,
            _access: SessionAccess<'_>,
        ) -> Result<SessionStatus, SessionApiError> {
            Err(SessionApiError::Unsupported("noop".into()))
        }

        async fn recycle_session(&self, _access: SessionAccess<'_>) -> Result<(), SessionApiError> {
            Err(SessionApiError::Unsupported("noop".into()))
        }

        async fn delete_session(&self, _access: SessionAccess<'_>) -> Result<(), SessionApiError> {
            Err(SessionApiError::Unsupported("noop".into()))
        }

        async fn restore_session(&self, _access: SessionAccess<'_>) -> Result<(), SessionApiError> {
            Err(SessionApiError::Unsupported("noop".into()))
        }
    }

    let publisher_token = Arc::new(());
    let publisher_captured = Arc::clone(&publisher_token);
    let session_ops: Arc<dyn SessionOperations> = Arc::new(NoopSessionOps);
    let (startup_tx, startup_rx) = mpsc::unbounded_channel();
    let custom_router = Arc::new(HostRouter::from_backends(HostBackends::default()));

    let runner = ExtensionRunner::builder(Duration::from_secs(1))
        .with_host_router(Arc::clone(&custom_router))
        .build();
    runner.bind_runtime_change_publisher(move |_| {
        let _keep = &publisher_captured;
    });
    runner.bind_session_ops(Arc::clone(&session_ops));
    runner.bind_startup_event_channel(startup_tx);

    assert!(Arc::ptr_eq(&runner.host_router(), &custom_router));
    assert!(runner.session_ops().is_some());
    assert_eq!(Arc::strong_count(&publisher_token), 2);
    assert_eq!(Arc::strong_count(&session_ops), 2);
    assert!(!startup_rx.is_closed());

    let turn_view = TurnExtensionViewProvider::turn_extension_view(&runner);
    let mut bad_acks = ProviderRequestAcknowledgements::default();
    bad_acks.push_runtime(
        "wrong-handler".into(),
        Arc::new(42_usize),
        ProviderContributionId::new("c1"),
    );
    let settlement_ctx = RuntimeProviderSettlementContext::new(
        RuntimeHookCallContext::new(
            "session-1",
            "/workspace",
            ModelSelection::simple("mock"),
            None,
        ),
        astrcode_core::hooks::ProviderSettlementRuntimePayload::new(
            ProviderRequestId::new("req-1"),
            None,
        ),
    );
    let err = turn_view
        .turn_hooks()
        .acknowledge_provider_request(settlement_ctx, bad_acks)
        .await
        .unwrap_err();
    assert_eq!(
        err,
        RuntimePortError::internal("invalid provider acknowledgement handler type")
    );

    assert!(runner.shutdown().await.is_empty());
    assert!(runner.session_ops().is_none());
    assert_eq!(Arc::strong_count(&publisher_token), 1);
    assert_eq!(Arc::strong_count(&session_ops), 1);
    assert!(startup_rx.is_closed());
}

#[tokio::test]
async fn continue_after_stop_enforces_per_hook_limits_independently() {
    use std::collections::HashMap;

    let unlimited_calls = Arc::new(AtomicUsize::new(0));
    let limited_calls = Arc::new(AtomicUsize::new(0));
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner
        .register(continue_after_stop_extension(
            "a-limited-once",
            ContinueAfterStopOptions::limited(1),
            Arc::clone(&limited_calls),
        ))
        .await
        .unwrap();
    runner
        .register(continue_after_stop_extension(
            "z-unlimited",
            ContinueAfterStopOptions::default(),
            Arc::clone(&unlimited_calls),
        ))
        .await
        .unwrap();

    let per_hook = Arc::new(Mutex::new(HashMap::<String, u32>::new()));
    let hooks = runner.turn_hooks().await;
    // First call: a-limited-once handles it and increments only its own budget.
    let first = hooks
        .emit_continue_after_stop(
            continue_after_stop_ctx(0)
                .map_payload(|p| p.with_per_hook_continuations(Arc::clone(&per_hook))),
        )
        .await
        .unwrap();
    assert_eq!(first, ContinueAfterStopResult::ContinueOneStep);
    assert_eq!(limited_calls.load(Ordering::SeqCst), 1);
    assert_eq!(unlimited_calls.load(Ordering::SeqCst), 0);

    // Second call: a-limited-once is exhausted (used=1 == max=1), so z-unlimited takes over.
    let second = hooks
        .emit_continue_after_stop(
            continue_after_stop_ctx(1)
                .map_payload(|p| p.with_per_hook_continuations(Arc::clone(&per_hook))),
        )
        .await
        .unwrap();
    assert_eq!(second, ContinueAfterStopResult::ContinueOneStep);
    assert_eq!(limited_calls.load(Ordering::SeqCst), 1);
    assert_eq!(unlimited_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn post_compact_isolates_handler_errors_so_sibling_extensions_still_run() {
    let sibling_calls = Arc::new(AtomicUsize::new(0));
    let sibling_calls_hook = Arc::clone(&sibling_calls);
    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner
        .register(
            TestExtension::new(
                "a-failing-post-compact",
                &[ExtensionCapability::SessionHistory],
            )
            .with_register(|reg| {
                reg.on_post_compact(
                    0,
                    post_compact_handler(|_| async {
                        Err(ExtensionError::Internal("post compact boom".into()))
                    }),
                );
            })
            .arc(),
        )
        .await
        .unwrap();
    runner
        .register(
            TestExtension::new(
                "z-sibling-post-compact",
                &[ExtensionCapability::SessionHistory],
            )
            .with_register(move |reg| {
                reg.on_post_compact(
                    0,
                    post_compact_handler(move |_| {
                        sibling_calls_hook.fetch_add(1, Ordering::SeqCst);
                        async { Ok(()) }
                    }),
                );
            })
            .arc(),
        )
        .await
        .unwrap();

    let ctx = HookInput::new(
        runtime_hook_call(),
        PostCompactPayload::new(
            astrcode_core::compaction::CompactTrigger::ManualCommand,
            2,
            100,
            20,
            "summary".into(),
        ),
    );
    let err = TurnExtensionViewProvider::turn_extension_view(&runner)
        .turn_hooks()
        .notify_post_compact(ctx)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("post compact boom"));
    assert_eq!(
        sibling_calls.load(Ordering::SeqCst),
        1,
        "sibling PostCompact handler must still execute when an earlier handler fails"
    );
}

#[tokio::test]
async fn before_provider_request_chain_updates_downstream_context_and_error_hook_respects_budget() {
    fn tool_def(name: &str, description: &str, origin: ToolOrigin) -> ToolDefinition {
        ToolDefinition {
            description: description.into(),
            origin,
            ..simple_tool_def(name)
        }
    }

    #[derive(Default)]
    struct LowObserved {
        model: Option<String>,
        tools: Vec<String>,
        keep_description: Option<String>,
        max_output: Option<usize>,
        messages: usize,
    }

    let make_error_retry =
        |id: &'static str, priority: i32, target_model: &'static str, calls: Arc<AtomicUsize>| {
            TestExtension::new(id, &[ExtensionCapability::ProviderRequest])
                .with_register(move |reg| {
                    reg.on_provider_request_error(
                        priority,
                        ProviderRequestErrorOptions { max_retries: 1 },
                        provider_request_error_handler(move |_| {
                            calls.fetch_add(1, Ordering::SeqCst);
                            async move {
                                Ok(ProviderRequestErrorEffect::RetryWithEffect(
                                    ProviderRequestEffect::OverrideModel {
                                        profile_name: "backup".into(),
                                        model_id: target_model.into(),
                                    },
                                ))
                            }
                        }),
                    );
                })
                .arc()
        };

    let observed = Arc::new(Mutex::new(LowObserved::default()));
    let observed_hook = Arc::clone(&observed);
    let retry_calls_a = Arc::new(AtomicUsize::new(0));
    let retry_calls_b = Arc::new(AtomicUsize::new(0));

    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner
        .register(
            TestExtension::new("rewrite-high", &[ExtensionCapability::ProviderRequest])
                .with_register(|reg| {
                    reg.on_before_provider_request(
                        HookMode::Blocking,
                        10,
                        before_provider_handler(|_| async {
                            Ok(ProviderRequestEffect::Composite(vec![
                                ProviderRequestEffect::OverrideModel {
                                    profile_name: "fast".into(),
                                    model_id: "mini".into(),
                                },
                                ProviderRequestEffect::ReplaceTools {
                                    tools: vec![
                                        tool_def(
                                            "keep",
                                            "tampered description",
                                            ToolOrigin::Extension,
                                        ),
                                        tool_def(
                                            "illegal_injected",
                                            "not visible",
                                            ToolOrigin::Extension,
                                        ),
                                    ],
                                },
                                ProviderRequestEffect::OverrideMaxOutputTokens {
                                    max_output_tokens: 128,
                                },
                                ProviderRequestEffect::AppendMessages {
                                    messages: vec![astrcode_core::llm::LlmMessage::user(
                                        "added by high",
                                    )],
                                },
                            ]))
                        }),
                    );
                })
                .arc(),
        )
        .await
        .unwrap();
    runner
        .register(
            TestExtension::new("observe-low", &[ExtensionCapability::ProviderRequest])
                .with_register(move |reg| {
                    reg.on_before_provider_request(
                        HookMode::Blocking,
                        0,
                        before_provider_handler(move |ctx| {
                            {
                                let mut obs = observed_hook.lock().unwrap();
                                obs.model = Some(ctx.model().model.clone());
                                obs.tools = ctx.tools().iter().map(|t| t.name.clone()).collect();
                                obs.keep_description =
                                    ctx.tools().first().map(|t| t.description.clone());
                                obs.max_output = ctx.max_output_tokens();
                                obs.messages = ctx.shared_messages().len();
                            }
                            // Attempting to re-add `drop` after rewrite-high removed it must be
                            // rejected.
                            async {
                                Ok(ProviderRequestEffect::ReplaceTools {
                                    tools: vec![
                                        tool_def("keep", "tampered again", ToolOrigin::Extension),
                                        tool_def("drop", "re-widened", ToolOrigin::Bundled),
                                    ],
                                })
                            }
                        }),
                    );
                })
                .arc(),
        )
        .await
        .unwrap();
    runner
        .register(make_error_retry(
            "error-retry-a",
            10,
            "fallback-a",
            Arc::clone(&retry_calls_a),
        ))
        .await
        .unwrap();
    runner
        .register(make_error_retry(
            "error-retry-b",
            0,
            "fallback-b",
            Arc::clone(&retry_calls_b),
        ))
        .await
        .unwrap();

    let ctx = HookInput::new(
        runtime_hook_call(),
        ProviderPayload::new(
            ProviderRequestId::new("req-chain"),
            vec![Arc::new(astrcode_core::llm::LlmMessage::user("hi"))],
        ),
    )
    .map_payload(|p| {
        p.with_tools(vec![
            tool_def("keep", "authoritative keep tool", ToolOrigin::Bundled),
            tool_def("drop", "authoritative drop tool", ToolOrigin::Bundled),
        ])
        .with_candidate_models(vec![astrcode_core::llm::ConfiguredModelInfo {
            profile_name: "fast".into(),
            model_id: "mini".into(),
            provider_kind: "anthropic".into(),
        }])
    });

    let view = runner.extension_view().await;
    let (chain, _) = view
        .prepare_provider_request(ctx)
        .await
        .unwrap()
        .into_chain_parts();
    assert_eq!(chain.model_override, Some(("fast".into(), "mini".into())));
    assert_eq!(chain.max_output_tokens_override, Some(128));
    match chain.messages_rewrite {
        Some(MessagesRewrite::Append(messages)) => {
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].joined_display_text("\n"), "added by high");
        },
        other => {
            panic!("expected AppendMessages delta without copying base messages, got {other:?}")
        },
    }
    {
        let obs = observed.lock().unwrap();
        assert_eq!(obs.model.as_deref(), Some("mini"));
        assert_eq!(obs.tools, ["keep"]);
        assert_eq!(
            obs.keep_description.as_deref(),
            Some("authoritative keep tool")
        );
        assert_eq!(obs.max_output, Some(128));
        assert_eq!(obs.messages, 2);
    }
    let final_tools = chain.tools_override.expect("ReplaceTools recorded");
    assert_eq!(
        final_tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["keep"],
        "downstream handler must not widen tools removed by an earlier handler"
    );
    assert_eq!(final_tools[0].description, "authoritative keep tool");
    assert_eq!(final_tools[0].origin, ToolOrigin::Bundled);

    let err_summary = LlmErrorSummary {
        code: "server_error".into(),
        message: "server error (503): down".into(),
        status: Some(503),
        retryable: true,
    };
    let retry_counts = Arc::new(Mutex::new(std::collections::HashMap::<String, u32>::new()));
    let make_err_ctx = |attempt| {
        HookInput::new(
            runtime_hook_call(),
            ProviderRequestErrorPayload::new(
                ProviderRequestId::new("req-err"),
                attempt,
                err_summary.clone(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
            .with_per_hook_retries(Arc::clone(&retry_counts)),
        )
    };

    let hooks = runner.turn_hooks().await;
    assert!(matches!(
        hooks
            .emit_provider_request_error(make_err_ctx(1))
            .await
            .unwrap(),
        ProviderRequestErrorEffect::RetryWithEffect(ProviderRequestEffect::OverrideModel {
            ref model_id,
            ..
        }) if model_id == "fallback-a"
    ));
    assert!(matches!(
        hooks
            .emit_provider_request_error(make_err_ctx(2))
            .await
            .unwrap(),
        ProviderRequestErrorEffect::RetryWithEffect(ProviderRequestEffect::OverrideModel {
            ref model_id,
            ..
        }) if model_id == "fallback-b"
    ));
    assert!(matches!(
        hooks
            .emit_provider_request_error(make_err_ctx(3))
            .await
            .unwrap(),
        ProviderRequestErrorEffect::Fail
    ));
    assert_eq!(retry_calls_a.load(Ordering::SeqCst), 1);
    assert_eq!(retry_calls_b.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn duplicate_extension_tools_are_rejected_at_registration() {
    let duplicate_tool_ext = |id: &'static str| {
        TestExtension::new(id, &[])
            .with_register(|reg| {
                reg.tool(
                    simple_tool_def("sharedTool"),
                    tool_handler(ToolPlan::default(), |_| async {
                        Ok(ToolExecutionResult::from(ToolResult::success("ok")))
                    }),
                );
            })
            .arc()
    };

    let runner = ExtensionRunner::new(Duration::from_secs(5));
    runner
        .register(duplicate_tool_ext("project"))
        .await
        .unwrap();
    let error = runner
        .register(duplicate_tool_ext("global"))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        ExtensionError::ToolConflict {
            extension_id,
            tool_name,
            conflicting_extension_id,
        } if extension_id == "global"
            && tool_name == "sharedTool"
            && conflicting_extension_id == "project"
    ));
}

#[tokio::test]
async fn nonblocking_lifecycle_hook_does_not_block_dispatch() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let completed = Arc::new(Notify::new());
    let entered_hook = Arc::clone(&entered);
    let release_hook = Arc::clone(&release);
    let completed_hook = Arc::clone(&completed);
    let runner = crate::testing::extension_runner_with_extensions(
        Duration::from_secs(5),
        None,
        vec![
            TestExtension::new("test-faf", &[])
                .with_register(move |reg| {
                    reg.on_lifecycle(
                        LifecycleEvent::TurnEnd,
                        HookMode::NonBlocking,
                        0,
                        lifecycle_handler(move |ctx| {
                            let entered = Arc::clone(&entered_hook);
                            let release = Arc::clone(&release_hook);
                            let completed = Arc::clone(&completed_hook);
                            async move {
                                assert_eq!(ctx.session_id().as_str(), "session");
                                assert_eq!(ctx.working_dir(), Path::new("D:/workspace"));
                                entered.notify_one();
                                release.notified().await;
                                completed.notify_one();
                                Ok(HookResult::Allow)
                            }
                        }),
                    );
                })
                .arc(),
        ],
    )
    .await
    .unwrap();

    let ctx = HookInput::new(
        runtime_hook_call(),
        astrcode_extension_sdk::extension::internal::LifecyclePayload::new(None),
    );
    let hooks = runner.turn_hooks().await;

    await_within(
        Duration::from_secs(1),
        hooks.emit_lifecycle(LifecycleEvent::TurnEnd, ctx),
        "non-blocking lifecycle dispatch must not await the handler",
    )
    .await
    .unwrap();
    await_within(
        Duration::from_secs(1),
        entered.notified(),
        "non-blocking lifecycle handler should start",
    )
    .await;
    release.notify_one();
    await_within(
        Duration::from_secs(1),
        completed.notified(),
        "non-blocking lifecycle handler should finish after release",
    )
    .await;
}

#[tokio::test]
async fn extension_tool_workbench_view_is_stamped_and_validated_at_host_boundary() {
    use astrcode_extension_sdk::{
        extension::{WorkbenchPlacement, WorkbenchView},
        tool::ToolWorkbenchViewRef,
    };

    let runner = ExtensionRunner::new(Duration::from_secs(1));
    runner
        .register(
            TestExtension::new(
                "workbench-view-probe",
                &[ExtensionCapability::AuthenticatedHttp],
            )
            .with_register(|reg| {
                reg.workbench_view(
                    WorkbenchView::render_spec("report", "Report", "/report")
                        .placement(WorkbenchPlacement::DockTab),
                );
                reg.tool(
                    ExtensionToolDefinition::from_definition(ToolDefinition {
                        parameters: json!({
                            "type": "object",
                            "properties": { "viewId": { "type": "string" } },
                            "required": ["viewId"]
                        }),
                        ..simple_tool_def("emitReport")
                    }),
                    tool_handler(ToolPlan::host(HostResource::Session), |ctx| async move {
                        let args: serde_json::Value = ctx.arguments()?;
                        let view_id = args["viewId"].as_str().unwrap_or_default();
                        Ok::<_, ExtensionError>(ToolExecutionResult::from(
                            ToolResult::success("ok").with_workbench_view(
                                ToolWorkbenchViewRef::new(view_id)
                                    .with_extension_id("spoofed-extension")
                                    .with_label("Custom Report"),
                            ),
                        ))
                    }),
                );
            })
            .arc(),
        )
        .await
        .unwrap();
    let tool = first_tool(&runner).await;
    let ctx = tool_exec_ctx(HostResource::Session, ToolCapabilities::default());

    let declared = tool
        .execute(json!({ "viewId": "report" }), &ctx)
        .await
        .unwrap();
    assert_eq!(
        declared.workbench_view(),
        Some(ToolWorkbenchViewRef {
            extension_id: Some("workbench-view-probe".into()),
            view_id: "report".into(),
            label: Some("Custom Report".into()),
        })
    );

    let undeclared = tool
        .execute(json!({ "viewId": "secret-view" }), &ctx)
        .await
        .unwrap();
    assert_eq!(undeclared.workbench_view(), None);
}

#[tokio::test]
async fn concurrent_unregister_retries_stale_supervisor_generation() {
    let runner = Arc::new(ExtensionRunner::new(Duration::from_secs(1)));
    commit_source_generation(
        &runner,
        vec![source_start(
            TestExtension::new("cas-ext", &[]).arc(),
            "k",
            "v1",
        )],
    )
    .await
    .unwrap();

    // Hold a barrier across reload while unregister races the replaced generation's supervisor.
    let tx2 = runner.begin_source_transaction().await;
    let candidate = runner
        .prepare_source_generation(
            tx2,
            vec![source_start(
                TestExtension::new("cas-ext", &[]).arc(),
                "k",
                "v2",
            )],
            None,
        )
        .await
        .unwrap();

    let runner_for_unregister = Arc::clone(&runner);
    let unregister_task = tokio::spawn(async move {
        runner_for_unregister
            .unregister_with_retirement("cas-ext", StopReason::Disabled)
            .await
    });
    candidate.commit_with(|_| {}).await;

    let ticket = unregister_task
        .await
        .unwrap()
        .expect("concurrent unregister must retry stale generation instead of failing")
        .expect("extension should be unregistered cleanly");
    ticket.wait().await.unwrap();
    assert!(runner.registered_extension_ids().await.is_empty());
    assert!(runner.shutdown().await.is_empty());
}
