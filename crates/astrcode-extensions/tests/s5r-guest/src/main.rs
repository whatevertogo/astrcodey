//! s5r 扩展 E2E guest — 使用 Worker SDK（manifest 与 handler 一体注册）。

use std::{
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use astrcode_extension_sdk::{
    WireErrorCode,
    builder::tool,
    extension::{
        CustomEventDeclaration, CustomEventDelivery, ExtensionHttpDispatchRequest,
        ExtensionHttpMethod, ExtensionHttpResponse, ExtensionHttpRoute,
    },
    tool::ExecutionMode,
    wire::ErrorPayload,
};
use astrcode_extension_worker::worker_prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};

static PARALLEL_ACTIVE: AtomicU32 = AtomicU32::new(0);
static PARALLEL_PEAK: AtomicU32 = AtomicU32::new(0);

const EXT_ID: &str = "s5r-guest-demo";

fn no_resources() -> ToolPlannerFn {
    tool_planner(|_| async { Ok(ToolPlan::default()) })
}

fn host_resource(resource: HostResource) -> ToolPlannerFn {
    tool_planner(move |_| async move { Ok(ToolPlan::new([ResourceAccess::host(resource)])) })
}

fn read_probe() -> ToolPlannerFn {
    tool_planner(|ctx| async move {
        Ok(ToolPlan::new([ResourceAccess::read_file(
            ctx.working_dir().join("probe.txt"),
        )]))
    })
}

fn workspace_text(output: HostWorkspaceReadOutput) -> Result<String, ErrorPayload> {
    match output {
        HostWorkspaceReadOutput::Text { content, .. } => Ok(content),
        HostWorkspaceReadOutput::Image { .. } | HostWorkspaceReadOutput::Binary { .. } => {
            Err(ErrorPayload::new(
                WireErrorCode::InvalidResponse,
                "probe.txt must be UTF-8 text",
            ))
        },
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

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("s5r guest failed: {} ({})", error.message, error.code);
        std::process::exit(1);
    }
}

async fn run() -> Result<(), ErrorPayload> {
    if let Ok(id) = std::env::var("ASTRCODE_TEST_SERVICE_ID") {
        let mut worker = Worker::new(&id, "1");
        let key = format!("{id}.echo@1").parse().map_err(|e| ErrorPayload::new(WireErrorCode::InvalidInput, e))?;
        for name in ["native.echo@1", "worker-b.echo@1"] {
            worker.allow_service(name.parse().map_err(|e| ErrorPayload::new(WireErrorCode::InvalidInput, e))?);
        }
        worker.service(key, service_handler(|input, context| async move {
            if input == json!("crash") { std::process::exit(7); }
            if let Some(target) = input.get("target").and_then(Value::as_str) {
                let key = target.parse().map_err(|e| ErrorPayload::new(WireErrorCode::InvalidInput, e))?;
                return HostClient::services().invoke(&key, json!({})).await;
            }
            Ok(json!({ "provider": context.extension_id(), "caller": context.caller_extension_id(), "workspace": context.working_dir(), "session": context.session_id() }))
        }))?;
        return worker.run_stdio().await;
    }

    let mut worker = Worker::new(EXT_ID, "0.1.0");
    worker
        .capability(ExtensionCapability::Model)
        .capability(ExtensionCapability::EmitCustomEvents)
        .capability(ExtensionCapability::WorkspaceRead)
        .capability(ExtensionCapability::SessionInspect)
        .capability(ExtensionCapability::PublicHttp)
        .capability(ExtensionCapability::PublicHttpDispatch)
        .capability(ExtensionCapability::ToolIntercept)
        .custom_event(CustomEventDeclaration {
            event_type: "s5r_guest.probe".into(),
            schema_version: 1,
            delivery: CustomEventDelivery::SessionDurable,
            max_payload_bytes: 4096,
        });

    worker.tool(
        tool("ping")
            .description("Returns pong")
            .parameters(json!({ "type": "object", "properties": {} }))
            .build(),
        no_resources(),
        tool_handler(|_ctx| async { Ok(tool_text("pong", false)) }),
    )?;

    worker.tool(
        tool("call_context")
            .description("Return the host-attributed tool call context")
            .parameters(json!({ "type": "object", "properties": {} }))
            .build(),
        no_resources(),
        tool_handler(|ctx| async move {
            Ok(tool_text(
                json!({
                    "extension_id": ctx.extension_id(),
                    "session_id": ctx.session_id(),
                    "turn_id": ctx.turn_id(),
                    "tool_call_id": ctx.tool_call_id(),
                    "working_dir": ctx.working_dir().to_string_lossy(),
                })
                .to_string(),
                false,
            ))
        }),
    )?;

    worker.tool(
        tool("session_state_roundtrip")
            .description("Write and read extension-scoped session state")
            .parameters(json!({ "type": "object", "properties": {} }))
            .build(),
        host_resource(HostResource::Session),
        tool_handler(|_ctx| async move {
            HostClient::session_state()
                .write(HostSessionStateWriteRequest {
                    key: "typed-probe".into(),
                    content: "state-roundtrip-ok".into(),
                })
                .await?;
            let output = HostClient::session_state()
                .read(HostSessionStateReadRequest {
                    key: "typed-probe".into(),
                })
                .await?;
            Ok(tool_text(
                output.content.unwrap_or_else(|| "missing".into()),
                false,
            ))
        }),
    )?;

    worker.http_route(
        ExtensionHttpRoute::public(ExtensionHttpMethod::Post, "/s5r-probe/{id}"),
        http_handler(|request, _ctx| async move {
            let status =
                if request.path_params.get("id").map(String::as_str) == Some("invalid-status") {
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
    )?;

    worker.tool(
        tool("greet")
            .description("Greet")
            .parameters(json!({
                "type": "object",
                "properties": { "name": { "type": "string" } },
                "required": ["name"]
            }))
            .build(),
        no_resources(),
        tool_handler_args(|args: GreetArgs, _ctx| async move {
            Ok(tool_text(format!("hello, {}!", args.name), false))
        }),
    )?;

    worker.tool(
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
        no_resources(),
        tool_handler_args(|args: AddArgs, _ctx| async move {
            Ok(tool_text(
                format!("{} + {} = {}", args.a, args.b, args.a + args.b),
                false,
            ))
        }),
    )?;

    worker.tool(
        tool("ask_llm")
            .description("Ask small LLM")
            .parameters(json!({
                "type": "object",
                "properties": { "prompt": { "type": "string" } },
                "required": ["prompt"]
            }))
            .build(),
        host_resource(HostResource::Model),
        tool_handler_args(|args: AskLlmArgs, _ctx| async move {
            let output = HostClient::models()
                .chat(vec![LlmMessage::user(args.prompt)])
                .await?;
            Ok(tool_text(output.content, false))
        }),
    )?;

    worker.tool(
        tool("read_workspace")
            .description("Read probe.txt")
            .parameters(json!({ "type": "object" }))
            .build(),
        read_probe(),
        tool_handler(|_ctx| async move {
            let output = HostClient::workspace()
                .read(HostWorkspaceReadRequest {
                    path: "probe.txt".into(),
                    max_bytes: None,
                    line_offset: 0,
                    line_limit: None,
                })
                .await?;
            Ok(tool_text(
                format!("read probe.txt: {}", workspace_text(output)?),
                false,
            ))
        }),
    )?;

    worker.tool(
        tool("parallel_read_workspace")
            .description("Read probe.txt with a bounded parallel handler")
            .parameters(json!({
                "type": "object",
                "properties": { "delay_ms": { "type": "integer", "minimum": 0 } },
                "required": ["delay_ms"]
            }))
            .execution_mode(ExecutionMode::Parallel)
            .build(),
        read_probe(),
        tool_handler_args(|args: ParallelReadArgs, _ctx| async move {
            let _active = ParallelCallGuard::enter();
            tokio::time::sleep(Duration::from_millis(args.delay_ms)).await;
            let output = HostClient::workspace()
                .read(HostWorkspaceReadRequest {
                    path: "probe.txt".into(),
                    max_bytes: None,
                    line_offset: 0,
                    line_limit: None,
                })
                .await?;
            let peak = PARALLEL_PEAK.load(Ordering::SeqCst);
            Ok(tool_text(
                format!("content={} peak={peak}", workspace_text(output)?),
                false,
            ))
        }),
    )?;

    worker.tool(
        tool("inspect_sessions")
            .description("List host-visible sessions")
            .parameters(json!({ "type": "object" }))
            .build(),
        host_resource(HostResource::Session),
        tool_handler(|_ctx| async move {
            let output = HostClient::session_inspect().list().await?;
            Ok(tool_text(
                format!("session_count={}", output.sessions.len()),
                false,
            ))
        }),
    )?;

    worker.tool(
        tool("dispatch_public_http")
            .description("Dispatch to another extension's public HTTP route")
            .parameters(json!({ "type": "object" }))
            .build(),
        host_resource(HostResource::ExtensionHttp),
        tool_handler(|_ctx| async move {
            let forged = astrcode_extension_worker::testing::invoke_host(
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
                return Err(ErrorPayload::new(
                    WireErrorCode::InvalidInput,
                    format!("host accepted forged path params: {forged:?}"),
                ));
            }
            let response = HostClient::extension_http()
                .dispatch_public(
                    ExtensionHttpDispatchRequest::new(
                        ExtensionHttpMethod::Post,
                        "/dispatch-target/42",
                    )
                    .query("source=s5r")
                    .json_body(json!({ "from": "guest" })),
                )
                .await?;
            Ok(tool_text(response.body.to_string(), response.status >= 400))
        }),
    )?;

    worker.tool(
        tool("timeout_probe")
            .description("Tool execution timeout E2E")
            .parameters(json!({ "type": "object" }))
            .timeout(Duration::from_millis(50))
            .build(),
        no_resources(),
        tool_handler(|_| async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(tool_text("unexpected completion", false))
        }),
    )?;

    worker.tool(
        tool("slow")
            .description("Slow tool for cancel E2E")
            .parameters(json!({ "type": "object" }))
            .build(),
        no_resources(),
        tool_handler(|ctx| async move {
            for _ in 0..200 {
                if ctx.cancel_token().is_cancelled() {
                    return Ok(tool_text("cancelled", true));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Ok(tool_text("done", false))
        }),
    )?;

    worker.command(
        command("demo")
            .description("Demo slash command")
            .arguments(json!({ "type": "string" }))
            .requires_idle(true)
            .argument_completions(true)
            .priority(17)
            .availability(CommandAvailability::InteractiveOnly)
            .build(),
        command_handler(|ctx| async move {
            let data = match ctx.invocation() {
                WorkerCommandInvocation::Complete { cursor } => json!({
                    "items": [{
                        "label": ctx.argument(),
                        "insert_text": format!("{}-value", ctx.argument()),
                        "detail": cursor.to_string()
                    }],
                    "truncated": false
                }),
                WorkerCommandInvocation::Execute => json!({
                    "kind": "display",
                    "content": format!("s5r guest {} works!", ctx.command_name()),
                    "is_error": false
                }),
            };
            Ok(HandlerResult::effect(HandlerEffect::Ok, data))
        }),
    )?;

    worker.on_pre_tool_use(pre_tool_use_handler(
        |input: ToolUseHookInput, _ctx| async move {
            if input.tool_name == "emit_hook_probe" {
                // This probe must inherit the active hook's request-scoped event context.
                HostClient::events()
                    .emit(HostEventEmitRequest {
                        event_type: "s5r_guest.probe".into(),
                        schema_version: 1,
                        payload: json!({ "from": "pre_tool_use" }),
                    })
                    .await?;
                return Ok(PreToolUseResult::Allow);
            }
            if input.tool_name == "bash" {
                let cmd = input.tool_input["command"].as_str().unwrap_or("");
                if cmd.contains("rm -rf") {
                    return Ok(PreToolUseResult::Block {
                        reason: "dangerous rm -rf blocked by s5r-guest-demo".into(),
                    });
                }
            }
            Ok(PreToolUseResult::Allow)
        },
    ))?;

    worker
        .on_config_view(config_view_handler(|raw, enabled| async move {
            let obj = raw.as_object();
            let has_api_key = non_empty_trimmed(
                obj.and_then(|map| map.get("apiKey")).and_then(Value::as_str),
            )
            .is_some();
            let endpoint = non_empty_trimmed(
                obj.and_then(|map| map.get("endpoint"))
                    .and_then(Value::as_str),
            );
            Ok(json!({
                "enabled": enabled,
                "hasApiKey": has_api_key,
                "endpoint": endpoint,
            }))
        }))
        .on_config_update(config_update_handler(
            |mut current, patch, currently_enabled| async move {
                let patch: GuestConfigPatch = serde_json::from_value(patch).map_err(|error| {
                    ErrorPayload::new(
                        WireErrorCode::InvalidInput,
                        format!("invalid guest config patch: {error}"),
                    )
                })?;
                if let Some(endpoint) = patch.endpoint.as_deref()
                    && endpoint.trim().starts_with("invalid:")
                {
                    return Err(ErrorPayload::new(
                        WireErrorCode::InvalidInput,
                        "endpoint must not start with invalid:",
                    ));
                }
                if !current.is_object() {
                    current = json!({});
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
                Ok((
                    current,
                    ExtensionConfigUpdate {
                        enabled: patch.enabled,
                        warning,
                    },
                ))
            },
        ));

    worker.on_shutdown(|| async {
        let Ok(path) = std::env::var("S5R_GUEST_SHUTDOWN_MARKER") else {
            return Ok(());
        };
        std::fs::write(path, "shutdown").map_err(|error| {
            ErrorPayload::new(
                WireErrorCode::InternalError,
                format!("write shutdown marker: {error}"),
            )
        })
    });

    worker.run_stdio().await
}
