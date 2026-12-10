use std::sync::{Arc, Mutex};

use astrcode_core::{
    config::ModelSelection,
    llm::{LlmError, LlmEvent, LlmMessage, LlmProvider, LlmRequest, ModelLimits},
    tool::{ToolCapabilities, ToolExecutionContext, ToolHostServices, access::ResourceLease},
    types::SessionId,
};
use astrcode_extension_sdk::{
    builder::manifest,
    extension::{
        Extension, ExtensionCall, ExtensionCapability, ExtensionError, HookMode, HookResult,
        LifecycleContext, LifecycleEvent, LifecycleHandler, Registrar, ToolContext, ToolHandler,
        ToolPlanContext,
        internal::{HookInput, LifecyclePayload, RuntimeHookCallContext},
    },
    tool::{ToolDefinition, ToolOrigin, ToolPlan, ToolResult},
};
use astrcode_extensions::{HostBackends, HostRouter, testing::extension_runner_with_extensions};

struct TaggedProvider(&'static str);

#[async_trait::async_trait]
impl LlmProvider for TaggedProvider {
    async fn generate_request(
        &self,
        _request: LlmRequest,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        sender
            .send(LlmEvent::ContentDelta {
                delta: self.0.to_owned(),
            })
            .unwrap();
        sender
            .send(LlmEvent::Done {
                finish_reason: "stop".into(),
            })
            .unwrap();
        Ok(receiver)
    }

    fn model_limits(&self) -> ModelLimits {
        ModelLimits {
            max_input_tokens: 4_096,
            max_output_tokens: 1_024,
        }
    }
}

struct LiveProvider {
    current: Mutex<Arc<dyn LlmProvider>>,
}

impl LiveProvider {
    fn new(current: Arc<dyn LlmProvider>) -> Self {
        Self {
            current: Mutex::new(current),
        }
    }

    fn publish(&self, provider: Arc<dyn LlmProvider>) {
        *self.current.lock().unwrap() = provider;
    }

    fn current(&self) -> Arc<dyn LlmProvider> {
        Arc::clone(&self.current.lock().unwrap())
    }
}

#[async_trait::async_trait]
impl LlmProvider for LiveProvider {
    async fn generate_request(
        &self,
        request: LlmRequest,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        self.current().generate_request(request).await
    }

    fn model_limits(&self) -> ModelLimits {
        self.current().model_limits()
    }
}

struct ModelBindingProbeExtension {
    hook_calls: Arc<Mutex<Vec<String>>>,
}

struct ModelBindingProbeHook {
    calls: Arc<Mutex<Vec<String>>>,
}

struct ModelBindingProbeTool;

#[async_trait::async_trait]
impl Extension for ModelBindingProbeExtension {
    fn manifest(&self) -> astrcode_extension_sdk::extension::ExtensionManifest {
        manifest("turn-model-binding-probe")
            .version("test")
            .capability(ExtensionCapability::Model)
            .build()
    }

    fn register(&self, registrar: &mut Registrar) {
        registrar.on_lifecycle(
            LifecycleEvent::TurnStart,
            HookMode::Blocking,
            0,
            Arc::new(ModelBindingProbeHook {
                calls: Arc::clone(&self.hook_calls),
            }),
        );
        registrar.tool(
            ToolDefinition {
                name: "turnModelBindingProbe".into(),
                description: "Exercises turn-scoped Host model bindings".into(),
                parameters: serde_json::json!({ "type": "object" }),
                strict: false,
                origin: ToolOrigin::Extension,
            },
            Arc::new(ModelBindingProbeTool),
        );
    }
}

async fn invoke_model(call: &impl ExtensionCall) -> Result<String, ExtensionError> {
    let models = call.host().models()?;
    let response = models.chat(vec![LlmMessage::user("probe")]).await?;
    Ok(response.content)
}

#[async_trait::async_trait]
impl LifecycleHandler for ModelBindingProbeHook {
    async fn handle(&self, ctx: LifecycleContext) -> Result<HookResult, ExtensionError> {
        let output = invoke_model(&ctx).await?;
        self.calls.lock().unwrap().push(output);
        Ok(HookResult::Allow)
    }
}

#[async_trait::async_trait]
impl ToolHandler for ModelBindingProbeTool {
    async fn plan(&self, _ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        Ok(ToolPlan::host(
            astrcode_core::tool::access::HostResource::Model,
        ))
    }

    async fn execute(
        &self,
        ctx: ToolContext,
    ) -> Result<astrcode_extension_sdk::tool::ToolExecutionResult, ExtensionError> {
        Ok(ToolResult::success(invoke_model(&ctx).await?).into())
    }
}

fn runtime_hook_call(provider: Arc<dyn LlmProvider>) -> RuntimeHookCallContext {
    RuntimeHookCallContext::new(
        "session",
        "/workspace",
        ModelSelection::simple("session-model"),
        None,
    )
    .with_turn_id("turn")
    .with_llm_provider(provider)
}

fn tool_context(provider: Arc<dyn LlmProvider>) -> ToolExecutionContext {
    ToolExecutionContext::new(
        SessionId::new("session"),
        "/workspace",
        Some("call".into()),
        None,
        ToolCapabilities {
            host: ToolHostServices {
                llm_provider: Some(provider),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .with_turn_id("turn".into())
    .with_resource_lease(ResourceLease::from_plan(&ToolPlan::host(
        astrcode_core::tool::access::HostResource::Model,
    )))
}

#[tokio::test]
async fn hooks_and_tools_keep_their_turn_models_after_live_publication() {
    let old_provider: Arc<dyn LlmProvider> = Arc::new(TaggedProvider("old-session"));
    let new_provider: Arc<dyn LlmProvider> = Arc::new(TaggedProvider("new-session"));
    let live_provider = Arc::new(LiveProvider::new(Arc::clone(&old_provider)));
    let router = Arc::new(HostRouter::from_backends(HostBackends {
        default_llm: Some(live_provider.clone()),
        ..Default::default()
    }));
    let hook_calls = Arc::new(Mutex::new(Vec::new()));
    let runner = extension_runner_with_extensions(
        std::time::Duration::from_secs(1),
        Some(router),
        vec![Arc::new(ModelBindingProbeExtension {
            hook_calls: Arc::clone(&hook_calls),
        })],
    )
    .await
    .unwrap();
    let tool = runner
        .tool_catalog_snapshot_typed("/workspace")
        .await
        .tools
        .into_iter()
        .find(|tool| tool.definition().name == "turnModelBindingProbe")
        .unwrap();
    let old_hook = HookInput::new(
        runtime_hook_call(Arc::clone(&old_provider)),
        LifecyclePayload::new(None),
    );
    let old_tool = tool_context(Arc::clone(&old_provider));

    live_provider.publish(Arc::clone(&new_provider));

    runner
        .turn_hooks()
        .await
        .emit_lifecycle(LifecycleEvent::TurnStart, old_hook)
        .await
        .unwrap();
    let old_tool_result = tool
        .execute(serde_json::json!({}), &old_tool)
        .await
        .unwrap();

    runner
        .turn_hooks()
        .await
        .emit_lifecycle(
            LifecycleEvent::TurnStart,
            HookInput::new(
                runtime_hook_call(Arc::clone(&new_provider)),
                LifecyclePayload::new(None),
            ),
        )
        .await
        .unwrap();
    let new_tool_result = tool
        .execute(serde_json::json!({}), &tool_context(new_provider))
        .await
        .unwrap();

    assert_eq!(
        hook_calls.lock().unwrap().as_slice(),
        ["old-session", "new-session"]
    );
    assert_eq!(old_tool_result.content, "old-session");
    assert_eq!(new_tool_result.content, "new-session");
}
