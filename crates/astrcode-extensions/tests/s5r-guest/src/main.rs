//! s5r 扩展 E2E guest — 直接实现标准 SDK [`Extension`] 契约。

use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use astrcode_extension_sdk::{
    builder::{command, http_handler, manifest, tool, tool_handler},
    config::{apply_optional_string_field, apply_secret_field, non_empty_trimmed},
    extension::{
        CommandAvailability, CommandCompletionContext, CommandCompletionItem, CommandCompletions,
        CommandContext, CommandHandler, CustomEventDeclaration, CustomEventDelivery, Extension,
        ExtensionCall, ExtensionCapability, ExtensionCommandResult, ExtensionConfigUpdate,
        ExtensionError, ExtensionHttpDispatchRequest, ExtensionHttpMethod, ExtensionHttpResponse,
        ExtensionHttpRoute, ExtensionManifest, ExtensionStopContext, PreToolUseContext,
        PreToolUseHandler, PreToolUseResult, Registrar, ServiceContext, ServiceHandler, ServiceKey,
        ToolPlanContext,
    },
    host::{
        HostError, HostSessionStateReadRequest, HostSessionStateWriteRequest,
        HostWorkspaceReadOutput, HostWorkspaceReadRequest,
    },
    llm::LlmMessage,
    tool::{ExecutionMode, HostResource, ResourceAccess, ToolPlan, ToolResult},
    wire::WireErrorCode,
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

static PARALLEL_ACTIVE: AtomicU32 = AtomicU32::new(0);
static PARALLEL_PEAK: AtomicU32 = AtomicU32::new(0);

const EXT_ID: &str = "s5r-guest-demo";

async fn no_resources(_ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
    Ok(ToolPlan::default())
}

async fn read_probe(ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
    Ok(ToolPlan::new([ResourceAccess::read_file(
        ctx.working_dir().join("probe.txt"),
    )]))
}

fn workspace_text(output: HostWorkspaceReadOutput) -> Result<String, ExtensionError> {
    match output {
        HostWorkspaceReadOutput::Text { content, .. } => Ok(content),
        HostWorkspaceReadOutput::Image { .. } | HostWorkspaceReadOutput::Binary { .. } => Err(
            ExtensionError::Internal("probe.txt must be UTF-8 text".into()),
        ),
    }
}

#[derive(Deserialize)]
struct GreetArgs {
    name: String,
}

#[derive(Deserialize)]
struct AddArgs {
    a: i64,
    b: i64,
}

#[derive(Deserialize)]
struct AskLlmArgs {
    prompt: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GuestConfigPatch {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    clear_api_key: bool,
    #[serde(default)]
    endpoint: Option<String>,
}

#[derive(Deserialize)]
struct ParallelReadArgs {
    delay_ms: u64,
}

struct ParallelCallGuard;

impl ParallelCallGuard {
    fn enter() -> Self {
        let active = PARALLEL_ACTIVE.fetch_add(1, Ordering::SeqCst) + 1;
        PARALLEL_PEAK.fetch_max(active, Ordering::SeqCst);
        Self
    }
}

impl Drop for ParallelCallGuard {
    fn drop(&mut self) {
        PARALLEL_ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

struct ServiceProbeExtension {
    id: String,
    service_key: ServiceKey,
    allowed: Vec<ServiceKey>,
}

struct EchoServiceHandler;

#[async_trait]
impl ServiceHandler for EchoServiceHandler {
    async fn invoke(&self, context: ServiceContext, input: Value) -> Result<Value, HostError> {
        if input == json!("crash") {
            std::process::exit(7);
        }
        if let Some(target) = input.get("target").and_then(Value::as_str) {
            let key: ServiceKey = target
                .parse()
                .map_err(|error| HostError::new(WireErrorCode::InvalidInput, error))?;
            return context.host().services()?.invoke(&key, json!({})).await;
        }
        Ok(json!({
            "provider": context.extension_id(),
            "caller": context.caller_extension_id(),
            "workspace": context.working_dir(),
            "session": context.session_id(),
        }))
    }
}

impl Extension for ServiceProbeExtension {
    fn manifest(&self) -> ExtensionManifest {
        self.allowed
            .iter()
            .cloned()
            .fold(manifest(&self.id).version("1"), |builder, key| {
                builder.allow_service(key)
            })
            .build()
    }

    fn register(&self, registrar: &mut Registrar) {
        registrar.service(self.service_key.clone(), Arc::new(EchoServiceHandler));
    }
}

struct S5rGuestExtension;

struct DemoCommandHandler;

#[async_trait]
impl CommandHandler for DemoCommandHandler {
    async fn execute(&self, ctx: CommandContext) -> Result<ExtensionCommandResult, ExtensionError> {
        Ok(ExtensionCommandResult::display(
            format!("s5r guest {} works!", ctx.command_name()),
            false,
        ))
    }

    async fn complete(
        &self,
        ctx: CommandCompletionContext,
    ) -> Result<CommandCompletions, ExtensionError> {
        Ok(CommandCompletions {
            items: vec![CommandCompletionItem {
                label: ctx.argument().to_owned(),
                insert_text: format!("{}-value", ctx.argument()),
                detail: Some(ctx.cursor().to_string()),
            }],
            truncated: false,
        })
    }

    fn supports_argument_completions(&self) -> bool {
        true
    }
}

struct GuestPreToolUseHook;

#[async_trait]
impl PreToolUseHandler for GuestPreToolUseHook {
    async fn handle(&self, ctx: PreToolUseContext) -> Result<PreToolUseResult, ExtensionError> {
        if ctx.tool_name() == "emit_hook_probe" {
            // This probe must inherit the active hook's request-scoped event context.
            ctx.events()
                .emit("s5r_guest.probe", &json!({ "from": "pre_tool_use" }))
                .await
                .map_err(|error| ExtensionError::Internal(error.to_string()))?;
            return Ok(PreToolUseResult::Allow);
        }
        if ctx.tool_name() == "bash" {
            let cmd = ctx.tool_input()["command"].as_str().unwrap_or("");
            if cmd.contains("rm -rf") {
                return Ok(PreToolUseResult::Block {
                    reason: "dangerous rm -rf blocked by s5r-guest-demo".into(),
                });
            }
        }
        Ok(PreToolUseResult::Allow)
    }
}

#[async_trait]
impl Extension for S5rGuestExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest(EXT_ID)
            .version("0.1.0")
            .capability(ExtensionCapability::Model)
            .capability(ExtensionCapability::EmitCustomEvents)
            .capability(ExtensionCapability::WorkspaceRead)
            .capability(ExtensionCapability::SessionInspect)
            .capability(ExtensionCapability::PublicHttp)
            .capability(ExtensionCapability::PublicHttpDispatch)
            .capability(ExtensionCapability::ToolIntercept)
            .build()
    }

    fn register(&self, registrar: &mut Registrar) {
        registrar.declare_custom_event(CustomEventDeclaration {
            event_type: "s5r_guest.probe".into(),
            schema_version: 1,
            delivery: CustomEventDelivery::SessionDurable,
            max_payload_bytes: 4096,
        });

        registrar.tool(
            tool("ping")
                .description("Returns pong")
                .parameters(json!({ "type": "object", "properties": {} }))
                .build(),
            tool_handler(no_resources, |_ctx| async {
                Ok(ToolResult::success("pong"))
            }),
        );

        registrar.tool(
            tool("call_context")
                .description("Return the host-attributed tool call context")
                .parameters(json!({ "type": "object", "properties": {} }))
                .build(),
            tool_handler(no_resources, |ctx| async move {
                Ok(ToolResult::success(
                    json!({
                        "extension_id": ctx.extension_id(),
                        "session_id": ctx.session_id().as_str(),
                        "turn_id": ctx.turn_id(),
                        "tool_call_id": ctx.call_id(),
                        "working_dir": ctx.working_dir().to_string_lossy(),
                    })
                    .to_string(),
                ))
            }),
        );

        registrar.tool(
            tool("session_state_roundtrip")
                .description("Write and read extension-scoped session state")
                .parameters(json!({ "type": "object", "properties": {} }))
                .build(),
            tool_handler(
                |_| async { Ok(ToolPlan::host(HostResource::Session)) },
                |ctx| async move {
                    let state = ctx.host().session_state()?;
                    state
                        .write(HostSessionStateWriteRequest {
                            key: "typed-probe".into(),
                            content: "state-roundtrip-ok".into(),
                        })
                        .await?;
                    let output = state
                        .read(HostSessionStateReadRequest {
                            key: "typed-probe".into(),
                        })
                        .await?;
                    Ok(ToolResult::success(
                        output.content.unwrap_or_else(|| "missing".into()),
                    ))
                },
            ),
        );

        registrar.http_route(
            ExtensionHttpRoute::public(ExtensionHttpMethod::Post, "/s5r-probe/{id}"),
            http_handler(|ctx| async move {
                let request = ctx.request();
                let status = if request.path_params.get("id").map(String::as_str)
                    == Some("invalid-status")
                {
                    99
                } else {
                    202
                };
                Ok(ExtensionHttpResponse::json(
                    status,
                    json!({
                        "id": request.path_params.get("id"),
                        "query": request.query,
                        "body": request.body,
                    }),
                ))
            }),
        );

        registrar.tool(
            tool("greet")
                .description("Greet")
                .parameters(json!({
                    "type": "object",
                    "properties": { "name": { "type": "string" } },
                    "required": ["name"]
                }))
                .build(),
            tool_handler(no_resources, |ctx| async move {
                let args: GreetArgs = ctx.arguments()?;
                Ok(ToolResult::success(format!("hello, {}!", args.name)))
            }),
        );

        registrar.tool(
            tool("add")
                .description("Add")
                .parameters(json!({
                    "type": "object",
                    "properties": {
                        "a": { "type": "integer" },
                        "b": { "type": "integer" }
                    },
                    "required": ["a", "b"]
                }))
                .build(),
            tool_handler(no_resources, |ctx| async move {
                let args: AddArgs = ctx.arguments()?;
                Ok(ToolResult::success(format!(
                    "{} + {} = {}",
                    args.a,
                    args.b,
                    args.a + args.b
                )))
            }),
        );

        registrar.tool(
            tool("ask_llm")
                .description("Ask small LLM")
                .parameters(json!({
                    "type": "object",
                    "properties": { "prompt": { "type": "string" } },
                    "required": ["prompt"]
                }))
                .build(),
            tool_handler(
                |_| async { Ok(ToolPlan::host(HostResource::Model)) },
                |ctx| async move {
                    let args: AskLlmArgs = ctx.arguments()?;
                    let output = ctx
                        .host()
                        .models()?
                        .chat(vec![LlmMessage::user(args.prompt)])
                        .await?;
                    Ok(ToolResult::success(output.content))
                },
            ),
        );

        registrar.tool(
            tool("read_workspace")
                .description("Read probe.txt")
                .parameters(json!({ "type": "object" }))
                .build(),
            tool_handler(read_probe, |ctx| async move {
                let output = ctx
                    .host()
                    .workspace()?
                    .read(HostWorkspaceReadRequest {
                        path: "probe.txt".into(),
                        max_bytes: None,
                        line_offset: 0,
                        line_limit: None,
                    })
                    .await?;
                Ok(ToolResult::success(format!(
                    "read probe.txt: {}",
                    workspace_text(output)?
                )))
            }),
        );

        registrar.tool(
            tool("parallel_read_workspace")
                .description("Read probe.txt with a bounded parallel handler")
                .parameters(json!({
                    "type": "object",
                    "properties": { "delay_ms": { "type": "integer", "minimum": 0 } },
                    "required": ["delay_ms"]
                }))
                .execution_mode(ExecutionMode::Parallel)
                .build(),
            tool_handler(read_probe, |ctx| async move {
                let args: ParallelReadArgs = ctx.arguments()?;
                let _active = ParallelCallGuard::enter();
                tokio::time::sleep(Duration::from_millis(args.delay_ms)).await;
                let output = ctx
                    .host()
                    .workspace()?
                    .read(HostWorkspaceReadRequest {
                        path: "probe.txt".into(),
                        max_bytes: None,
                        line_offset: 0,
                        line_limit: None,
                    })
                    .await?;
                let peak = PARALLEL_PEAK.load(Ordering::SeqCst);
                Ok(ToolResult::success(format!(
                    "content={} peak={peak}",
                    workspace_text(output)?
                )))
            }),
        );

        registrar.tool(
            tool("inspect_sessions")
                .description("List host-visible sessions")
                .parameters(json!({ "type": "object" }))
                .build(),
            tool_handler(
                |_| async { Ok(ToolPlan::host(HostResource::Session)) },
                |ctx| async move {
                    let output = ctx.host().session_inspect()?.list().await?;
                    Ok(ToolResult::success(format!(
                        "session_count={}",
                        output.sessions.len()
                    )))
                },
            ),
        );

        registrar.tool(
            tool("dispatch_public_http")
                .description("Dispatch to another extension's public HTTP route")
                .parameters(json!({ "type": "object" }))
                .build(),
            tool_handler(
                |_| async { Ok(ToolPlan::host(HostResource::ExtensionHttp)) },
                |ctx| async move {
                    let forged = astrcode_extension_worker::testing::invoke_host(
                        ctx.host(),
                        "astrcode.extension.http.public",
                        json!({
                            "method": "POST",
                            "path": "/dispatch-target/42",
                            "path_params": { "id": "forged" },
                            "query": "source=forged",
                            "body": { "from": "forged" }
                        }),
                    )
                    .await;
                    if !matches!(&forged, Err(error) if error.code == WireErrorCode::InvalidInput.as_str())
                    {
                        return Err(ExtensionError::invalid_input(
                            format!("host accepted forged path params: {forged:?}"),
                            None,
                        ));
                    }
                    let response = ctx
                        .host()
                        .extension_http()?
                        .dispatch_public(
                            ExtensionHttpDispatchRequest::new(
                                ExtensionHttpMethod::Post,
                                "/dispatch-target/42",
                            )
                            .query("source=s5r")
                            .json_body(json!({ "from": "guest" })),
                        )
                        .await?;
                    Ok(ToolResult::text(
                        response.body.to_string(),
                        response.status >= 400,
                        Default::default(),
                    ))
                },
            ),
        );

        registrar.tool(
            tool("timeout_probe")
                .description("Tool execution timeout E2E")
                .parameters(json!({ "type": "object" }))
                .timeout(Duration::from_millis(50))
                .build(),
            tool_handler(no_resources, |_| async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(ToolResult::success("unexpected completion"))
            }),
        );

        registrar.tool(
            tool("slow")
                .description("Slow tool for cancel E2E")
                .parameters(json!({ "type": "object" }))
                .build(),
            tool_handler(no_resources, |ctx| async move {
                for _ in 0..200 {
                    if ctx.cancellation().is_cancelled() {
                        return Ok(ToolResult::error("cancelled"));
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Ok(ToolResult::success("done"))
            }),
        );

        registrar.command(
            command("demo")
                .description("Demo slash command")
                .arguments(json!({ "type": "string" }))
                .requires_idle(true)
                .argument_completions(true)
                .priority(17)
                .availability(CommandAvailability::InteractiveOnly)
                .build(),
            Arc::new(DemoCommandHandler),
        );

        registrar.on_pre_tool_use(0, Arc::new(GuestPreToolUseHook));
    }

    async fn config_view(&self, raw: &Value, enabled: bool) -> Option<Value> {
        let obj = raw.as_object();
        let has_api_key = non_empty_trimmed(
            obj.and_then(|map| map.get("apiKey"))
                .and_then(Value::as_str),
        )
        .is_some();
        let endpoint = non_empty_trimmed(
            obj.and_then(|map| map.get("endpoint"))
                .and_then(Value::as_str),
        );
        Some(json!({
            "enabled": enabled,
            "hasApiKey": has_api_key,
            "endpoint": endpoint,
        }))
    }

    async fn apply_config_update(
        &self,
        current: &mut Value,
        patch: &Value,
        currently_enabled: bool,
    ) -> Option<Result<ExtensionConfigUpdate, ExtensionError>> {
        let patch: GuestConfigPatch = match serde_json::from_value(patch.clone()) {
            Ok(patch) => patch,
            Err(error) => {
                return Some(Err(ExtensionError::invalid_input(
                    format!("invalid guest config patch: {error}"),
                    None,
                )));
            },
        };
        if let Some(endpoint) = patch.endpoint.as_deref()
            && endpoint.trim().starts_with("invalid:")
        {
            return Some(Err(ExtensionError::invalid_input(
                "endpoint must not start with invalid:",
                None,
            )));
        }
        if !current.is_object() {
            *current = json!({});
        }
        if let Some(root) = current.as_object_mut() {
            apply_secret_field(
                root,
                "apiKey",
                patch.api_key.as_deref(),
                patch.clear_api_key,
            );
            apply_optional_string_field(root, "endpoint", patch.endpoint.as_deref());
        }
        let final_enabled = patch.enabled.unwrap_or(currently_enabled);
        let warning = (!final_enabled)
            .then(|| "s5r-guest-demo is disabled; enable it to activate".to_owned());
        Some(Ok(ExtensionConfigUpdate {
            enabled: patch.enabled,
            warning,
        }))
    }

    async fn stop(&self, _ctx: ExtensionStopContext) -> Result<(), ExtensionError> {
        let Ok(path) = std::env::var("S5R_GUEST_SHUTDOWN_MARKER") else {
            return Ok(());
        };
        std::fs::write(path, "shutdown")
            .map_err(|error| ExtensionError::Internal(format!("write shutdown marker: {error}")))
    }
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("s5r guest failed: {error}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    if let Ok(id) = std::env::var("ASTRCODE_TEST_SERVICE_ID") {
        let service_key = format!("{id}.echo@1").parse()?;
        let allowed = ["native.echo@1", "worker-b.echo@1"]
            .into_iter()
            .map(str::parse)
            .collect::<Result<Vec<ServiceKey>, String>>()?;
        return astrcode_extension_worker::run_stdio(ServiceProbeExtension {
            id,
            service_key,
            allowed,
        })
        .await
        .map_err(|e| format!("{} ({})", e.message, e.code));
    }

    astrcode_extension_worker::run_stdio(S5rGuestExtension)
        .await
        .map_err(|e| format!("{} ({})", e.message, e.code))
}
