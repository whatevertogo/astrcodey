use std::{
    collections::BTreeSet,
    panic::AssertUnwindSafe,
    path::PathBuf,
    sync::{Arc, Weak},
    time::Duration,
};

use astrcode_core::{
    runtime_ports::{
        RuntimePortError, ToolCatalogCompleteness, ToolCatalogDiagnostic, ToolCatalogMode,
        ToolCatalogProvider, ToolCatalogScope, ToolCatalogSnapshot,
    },
    tool::{
        Tool, ToolError, ToolExecutionContext, ToolExecutionPolicy, ToolExecutionResult,
        ToolPlanningContext, WORKBENCH_VIEW_METADATA_KEY,
    },
};
use astrcode_extension_sdk::{
    extension::{
        internal::{tool_context, tool_discovery_context, tool_plan_context},
        *,
    },
    tool::{ToolDefinition, ToolPlan, ToolResult},
};
use futures_util::FutureExt;

use super::{
    ExtensionCallContextFactory, ExtensionCallContextInput, ExtensionGenerationEntry,
    ExtensionRunner, ExtensionView, tool_catalog_cache::CatalogCacheLookup,
};

impl ExtensionView {
    /// 从 HandlerIndex 缓存收集工具适配器。
    #[cfg(any(test, feature = "testing"))]
    pub(crate) async fn tool_catalog_snapshot_typed(
        &self,
        working_dir: &str,
    ) -> ToolCatalogSnapshot {
        let scope = ToolCatalogScope {
            working_dir: working_dir.to_owned(),
            mode: ToolCatalogMode::WithDiscovery,
        };
        self.tool_catalog_snapshot_for_scope(&scope).await
    }

    pub(super) async fn tool_catalog_snapshot_for_scope(
        &self,
        scope: &ToolCatalogScope,
    ) -> ToolCatalogSnapshot {
        loop {
            match self.index.tool_catalog_cache.lookup_or_reserve(scope) {
                CatalogCacheLookup::Hit(snapshot) => return snapshot,
                CatalogCacheLookup::Wait(mut notification) => {
                    let _ = notification.changed().await;
                },
                CatalogCacheLookup::Build(build) => {
                    let snapshot = self.build_tool_catalog_snapshot(scope).await;
                    build.complete(snapshot.clone());
                    return snapshot;
                },
            }
        }
    }

    async fn build_tool_catalog_snapshot(&self, scope: &ToolCatalogScope) -> ToolCatalogSnapshot {
        let working_dir = &scope.working_dir;
        let index = &self.index;
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        let mut diagnostics = Vec::new();
        for entry in &index.static_tools {
            tools.push(Arc::new(HandlerTool::new(
                entry.definition.clone(),
                entry.execution_policy,
                Arc::clone(&entry.handler),
                entry.prompt_metadata.clone(),
                working_dir,
                &entry.generation,
                self,
            )));
        }
        if scope.mode == ToolCatalogMode::RegisteredOnly {
            return ToolCatalogSnapshot::complete(self.generation(), tools);
        }
        for entry in &index.tool_discoveries {
            let ext_id = entry.generation.extension_id.as_ref();
            let discovered = self
                .run_workspace_discovery(
                    ext_id,
                    "tool_discovery",
                    working_dir,
                    |call, working_dir, generation| {
                        entry.handler.discover(tool_discovery_context(
                            call,
                            working_dir,
                            generation,
                        ))
                    },
                )
                .await;
            match discovered {
                Ok(discovered) => {
                    for discovered_tool in discovered.into_tools() {
                        let (definition, execution_policy, handler, prompt_metadata) =
                            discovered_tool.into_parts();
                        tools.push(Arc::new(HandlerTool::new(
                            definition,
                            execution_policy,
                            handler,
                            prompt_metadata,
                            working_dir,
                            &entry.generation,
                            self,
                        )));
                    }
                },
                Err(error) => {
                    let message = error.to_string();
                    tracing::warn!(extension_id = %ext_id, error = %message);
                    diagnostics.push(ToolCatalogDiagnostic {
                        source: ext_id.to_owned(),
                        message,
                    });
                },
            }
        }
        ToolCatalogSnapshot {
            revision: self.generation(),
            tools,
            completeness: if diagnostics.is_empty() {
                ToolCatalogCompleteness::Complete
            } else {
                ToolCatalogCompleteness::Partial
            },
            diagnostics,
        }
    }
}

impl ExtensionRunner {
    #[cfg(any(test, feature = "testing"))]
    pub async fn tool_catalog_snapshot_typed(&self, working_dir: &str) -> ToolCatalogSnapshot {
        self.extension_view()
            .await
            .tool_catalog_snapshot_typed(working_dir)
            .await
    }
}

#[async_trait::async_trait]
impl ToolCatalogProvider for ExtensionView {
    fn revision(&self) -> u64 {
        self.generation()
    }

    async fn tool_catalog(
        &self,
        scope: &ToolCatalogScope,
    ) -> Result<ToolCatalogSnapshot, RuntimePortError> {
        Ok(self.tool_catalog_snapshot_for_scope(scope).await)
    }
}

/// 类型化工具适配器，将 `ToolHandler` 包装为 `Tool` trait 实现。
struct HandlerTool {
    definition: ToolDefinition,
    execution_policy: ToolExecutionPolicy,
    handler: Arc<dyn ToolHandler>,
    prompt_metadata: Option<astrcode_extension_sdk::tool::ToolPromptMetadata>,
    working_dir: String,
    extension_id: Arc<str>,
    capabilities: Arc<[ExtensionCapability]>,
    generation: Weak<ExtensionGenerationEntry>,
    operation_timeout: Duration,
    call_context_factory: ExtensionCallContextFactory,
    public_http_dispatcher: Arc<dyn crate::host_router::PublicHttpDispatcher>,
    service_dispatcher: Arc<super::service::ServiceDispatcher>,
}

impl HandlerTool {
    fn new(
        definition: ToolDefinition,
        execution_policy: ToolExecutionPolicy,
        handler: Arc<dyn ToolHandler>,
        prompt_metadata: Option<astrcode_extension_sdk::tool::ToolPromptMetadata>,
        working_dir: &str,
        generation: &Arc<ExtensionGenerationEntry>,
        view: &ExtensionView,
    ) -> Self {
        Self {
            definition,
            execution_policy,
            handler,
            prompt_metadata,
            working_dir: working_dir.to_owned(),
            extension_id: Arc::clone(&generation.extension_id),
            capabilities: Arc::clone(&generation.capabilities),
            generation: Arc::downgrade(generation),
            operation_timeout: view.operation_timeout,
            call_context_factory: view.call_context_factory.clone(),
            public_http_dispatcher: view.public_http_dispatcher_for_index(&view.index),
            service_dispatcher: super::service::ServiceDispatcher::for_index(
                &view.index,
                view.call_context_factory.clone(),
                view.operation_timeout,
            ),
        }
    }
}

#[async_trait::async_trait]
impl Tool for HandlerTool {
    fn definition(&self) -> ToolDefinition {
        self.definition.clone()
    }

    fn execution_policy(&self) -> ToolExecutionPolicy {
        self.execution_policy
    }

    fn prompt_metadata(&self) -> Option<astrcode_extension_sdk::tool::ToolPromptMetadata> {
        self.prompt_metadata.clone()
    }

    async fn plan(
        &self,
        arguments: &serde_json::Value,
        ctx: &ToolPlanningContext,
    ) -> Result<ToolPlan, ToolError> {
        let generation = self
            .generation
            .upgrade()
            .ok_or_else(|| ToolError::NotFound(self.definition.name.clone()))?;
        let draining = generation.admission.draining_token();
        let _admission = generation
            .admission
            .acquire()
            .await
            .map_err(extension_plan_error)?;
        let cancellation = ctx.cancellation().child_token();
        let plan_context = tool_plan_context(
            generation.extension_id.to_string(),
            ctx.session_id.clone(),
            ctx.turn_id.as_ref().map(ToString::to_string),
            PathBuf::from(&ctx.working_dir),
            self.definition.name.clone(),
            ctx.tool_call_id.clone(),
            arguments.clone(),
            cancellation.clone(),
        );
        let planning = tokio::time::timeout(
            self.operation_timeout,
            AssertUnwindSafe(self.handler.plan(plan_context)).catch_unwind(),
        );
        tokio::select! {
            biased;
            () = ctx.cancellation().cancelled() => {
                cancellation.cancel();
                Err(ToolError::Execution("tool planning cancelled".into()))
            },
            () = draining.cancelled() => {
                cancellation.cancel();
                Err(extension_plan_error(generation.admission.draining_error()))
            },
            result = planning => match result {
                Ok(Ok(result)) => result.map_err(extension_plan_error),
                Ok(Err(_)) => {
                    cancellation.cancel();
                    Err(ToolError::Execution(format!(
                        "extension {} tool `{}` planning panicked",
                        generation.extension_id, self.definition.name
                    )))
                },
                Err(_) => {
                    cancellation.cancel();
                    Err(ToolError::Timeout(self.operation_timeout.as_millis() as u64))
                },
            },
        }
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        ctx: &ToolExecutionContext,
    ) -> Result<ToolExecutionResult, ToolError> {
        let Some(generation) = self.generation.upgrade() else {
            return Ok(extension_error_result(
                &self.definition.name,
                &self.extension_id,
                ExtensionError::NotFound("extension generation is no longer available".into()),
            )
            .into());
        };
        let draining = generation.admission.draining_token();
        let _admission = match generation.admission.acquire().await {
            Ok(permit) => permit,
            Err(error) => {
                return Ok(extension_error_result(
                    &self.definition.name,
                    &generation.extension_id,
                    error,
                )
                .into());
            },
        };
        let resource_lease = ctx.resource_lease().cloned().ok_or_else(|| {
            ToolError::Execution(
                "extension tool execution requires an approved resource lease".into(),
            )
        })?;
        let session_id = ctx.scope.session_id.clone();
        let turn_id = ctx.turn_id().map(ToString::to_string);
        let working_dir = if !ctx.scope.working_dir.is_empty() {
            PathBuf::from(&ctx.scope.working_dir)
        } else {
            PathBuf::from(&self.working_dir)
        };
        let caller_cancellation = ctx.cancellation().clone();
        if caller_cancellation.is_cancelled() {
            return Ok(extension_error_result(
                &self.definition.name,
                &generation.extension_id,
                ExtensionError::Cancelled,
            )
            .into());
        }
        let call = self.call_context_factory.make_extension_call_context(
            &generation.extension_id,
            generation.instance_id,
            &generation.capabilities,
            &generation.custom_event_declarations,
            generation.tasks.clone(),
            ExtensionCallContextInput {
                session_id: Some(session_id.clone()),
                tool_call_id: ctx.scope.tool_call_id.clone(),
                working_dir: Some(working_dir.clone()),
                session_store_dir: ctx.capabilities.paths.store_dir.clone(),
                event_tx: ctx.scope.event_tx.clone(),
                event_causation: None,
                resource_lease: Some(resource_lease),
                file_observation_store: ctx.capabilities.files.observation_store.clone(),
                tool_result_reader: ctx.capabilities.host.result_reader.clone(),
                llm_provider: ctx.capabilities.host.llm_provider.clone(),
                model_id: (!ctx
                    .capabilities
                    .models
                    .model_id
                    .as_deref()
                    .unwrap_or_default()
                    .is_empty())
                .then(|| ctx.capabilities.models.model_id.clone())
                .flatten(),
                generation_gate: generation.generation_gate.clone(),
                public_http_dispatcher: Some(Arc::clone(&self.public_http_dispatcher)),
                service_dispatcher: Some(self.service_dispatcher.clone()),
                service_chain: Vec::new(),
                cancellation: caller_cancellation.child_token(),
                external_transport: generation.external_transport,
            },
        );
        let call_cancellation = call.cancellation().clone();
        let _call_lifetime = call_cancellation.clone().drop_guard();
        let model_id = self
            .capabilities
            .contains(&ExtensionCapability::Model)
            .then(|| ctx.capabilities.models.model_id.clone())
            .flatten();
        let available_tools: Arc<[ToolDefinition]> = ctx
            .capabilities
            .host
            .available_tools
            .clone()
            .unwrap_or_else(|| Arc::from([]));
        let ctx = tool_context(
            call,
            session_id,
            turn_id,
            working_dir,
            self.definition.name.clone(),
            ctx.scope.tool_call_id.clone(),
            arguments,
            model_id,
            available_tools,
        );
        let execution = async {
            let handler_future = AssertUnwindSafe(self.handler.execute(ctx)).catch_unwind();
            tokio::pin!(handler_future);
            tokio::select! {
                biased;
                result = &mut handler_future => unwrap_tool_panic(
                    &generation.extension_id,
                    &self.definition.name,
                    result,
                ),
                () = draining.cancelled() => {
                    call_cancellation.cancel();
                    Err(generation.admission.draining_error())
                },
                () = caller_cancellation.cancelled() => {
                    call_cancellation.cancel();
                    // Allow cooperative handlers (such as shell cleanup or partial-output poll) a
                    // bounded grace window to finish and return a structured cancellation result.
                    match tokio::time::timeout(self.operation_timeout, &mut handler_future).await {
                        Ok(result) => unwrap_tool_panic(
                            &generation.extension_id,
                            &self.definition.name,
                            result,
                        ),
                        Err(_) => Err(ExtensionError::Cancelled),
                    }
                },
            }
        };
        let execution = match self.execution_policy.timeout {
            Some(timeout) => match tokio::time::timeout(timeout, execution).await {
                Ok(result) => result,
                Err(_) => {
                    call_cancellation.cancel();
                    Err(ExtensionError::Timeout(
                        u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                    ))
                },
            },
            None => execution.await,
        };
        let mut result = match execution {
            Ok(result) => result,
            Err(err) => {
                return Ok(extension_error_result(
                    &self.definition.name,
                    &generation.extension_id,
                    err,
                )
                .into());
            },
        };

        normalize_workbench_view_metadata(
            result.result_mut(),
            &generation.extension_id,
            &generation.workbench_view_ids,
        );

        Ok(result)
    }
}

fn unwrap_tool_panic<T>(
    extension_id: &str,
    tool_name: &str,
    outcome: Result<Result<T, ExtensionError>, Box<dyn std::any::Any + Send>>,
) -> Result<T, ExtensionError> {
    match outcome {
        Ok(result) => result,
        Err(_) => Err(ExtensionError::Internal(format!(
            "extension {extension_id} tool `{tool_name}` panicked"
        ))),
    }
}

/// 在扩展工具返回边界校验并归一化 `workbenchView` 元数据：
/// 仅允许指向本扩展已注册的 `WorkbenchView`，并强制写入归属 `extensionId` 防止跨扩展伪造。
fn normalize_workbench_view_metadata(
    result: &mut ToolResult,
    extension_id: &str,
    registered_view_ids: &BTreeSet<String>,
) {
    if !result.metadata.contains_key(WORKBENCH_VIEW_METADATA_KEY) {
        return;
    }
    let Some(view_ref) = result.workbench_view() else {
        result.metadata.remove(WORKBENCH_VIEW_METADATA_KEY);
        tracing::warn!(
            extension_id,
            "dropping malformed workbenchView metadata from extension tool result"
        );
        return;
    };
    if !registered_view_ids.contains(&view_ref.view_id) {
        result.metadata.remove(WORKBENCH_VIEW_METADATA_KEY);
        tracing::warn!(
            extension_id,
            view_id = %view_ref.view_id,
            "dropping undeclared workbenchView metadata from extension tool result"
        );
        return;
    }
    result.set_workbench_view(view_ref.with_extension_id(extension_id));
}

fn extension_plan_error(error: ExtensionError) -> ToolError {
    match error {
        ExtensionError::InvalidInput { message, hint, .. } => {
            let detail = match hint {
                Some(hint) => format!("{message}\nHint: {hint}"),
                None => message,
            };
            ToolError::InvalidArguments(detail)
        },
        ExtensionError::Timeout(timeout_ms) => ToolError::Timeout(timeout_ms),
        ExtensionError::Blocked { reason } => ToolError::Blocked { reason },
        other => ToolError::Execution(other.to_string()),
    }
}

#[cfg(test)]
mod plan_error_tests {
    use super::*;

    #[test]
    fn invalid_plan_input_preserves_extension_hint() {
        let error = extension_plan_error(ExtensionError::invalid_input(
            "cannot mix command and shellId",
            Some("use shell_poll for an existing process".into()),
        ));

        assert!(matches!(
            error,
            ToolError::InvalidArguments(detail)
                if detail.contains("cannot mix command and shellId")
                    && detail.contains("use shell_poll for an existing process")
        ));
    }
}

/// 将 [`ExtensionError`] 转换为结构化的错误 [`ToolResult`]。
fn extension_error_result(tool_name: &str, extension_id: &str, err: ExtensionError) -> ToolResult {
    use astrcode_extension_sdk::tool::tool_metadata;

    let (message, suggestion) = match &err {
        ExtensionError::NotFound(_) => (
            format!("Tool `{tool_name}` is not available."),
            "This tool may have been unregistered. Try `tool_search_tool` to discover available \
             tools, or proceed without it.",
        ),
        ExtensionError::Timeout(ms) => (
            format!("Tool `{tool_name}` timed out after {ms}ms."),
            "The extension is still processing. Try again with a simpler request, or proceed \
             without this tool.",
        ),
        ExtensionError::Cancelled => (
            format!("Tool `{tool_name}` was cancelled."),
            "The current operation was cancelled; retry only if the caller starts a new attempt.",
        ),
        ExtensionError::Draining { .. } => (
            format!("Tool `{tool_name}` is temporarily unavailable while its extension reloads."),
            "Retry after the extension finishes reloading, or proceed without this tool.",
        ),
        ExtensionError::Blocked { reason } => (
            format!("Tool `{tool_name}` was blocked: {reason}"),
            "A hook policy prevented this. Read the reason and adjust your approach.",
        ),
        ExtensionError::InvalidInput { message, hint, .. } => (
            format!("Tool `{tool_name}` received invalid input: {message}"),
            hint.as_deref()
                .unwrap_or("Check the tool arguments against its declared schema."),
        ),
        ExtensionError::Host(error) => (
            format!("Tool `{tool_name}` host call failed: {}", error.message),
            error.hint.as_deref().unwrap_or(if error.retryable {
                "The host marked this failure retryable; verify current state before retrying."
            } else {
                "Check the extension capability and current call context before retrying."
            }),
        ),
        ExtensionError::Path(error) => (
            format!("Tool `{tool_name}` path is unavailable: {error}"),
            "Run the tool from the session context required by this extension.",
        ),
        ExtensionError::Internal(message) => (
            format!("Tool `{tool_name}` failed: {message}"),
            "Try different arguments or use another available tool. Do not retry the identical \
             call.",
        ),
        registration_error => (
            format!("Tool `{tool_name}` failed: {registration_error}"),
            "The extension is misconfigured. Disable or update it before retrying this tool.",
        ),
    };

    // suggestion 拼进 content 让 LLM 看到——metadata 不会进 LLM prompt。
    let content = format!("{message}\nSuggestion: {suggestion}");

    let mut metadata = tool_metadata([
        ("extensionId", serde_json::json!(extension_id)),
        ("toolName", serde_json::json!(tool_name)),
        ("suggestion", serde_json::json!(suggestion)),
    ]);
    if let ExtensionError::Timeout(ms) = &err {
        metadata.insert("timeoutMs".into(), serde_json::json!(ms));
    }
    if let ExtensionError::InvalidInput { code, hint, .. } = &err {
        metadata.insert("errorCode".into(), serde_json::json!(code));
        if let Some(hint) = hint {
            metadata.insert("hint".into(), serde_json::json!(hint));
        }
    }
    if matches!(&err, ExtensionError::Draining { .. }) {
        metadata.insert(
            "errorCode".into(),
            serde_json::json!(
                astrcode_extension_sdk::wire::WireErrorCode::ExtensionDraining.as_str()
            ),
        );
    }
    if matches!(&err, ExtensionError::Cancelled) {
        metadata.insert(
            "errorCode".into(),
            serde_json::json!(astrcode_extension_sdk::wire::WireErrorCode::Cancelled.as_str()),
        );
    }
    if let ExtensionError::Host(error) = &err {
        metadata.insert("errorCode".into(), serde_json::json!(error.code));
        metadata.insert("retryable".into(), serde_json::json!(error.retryable));
        if let Some(hint) = &error.hint {
            metadata.insert("hint".into(), serde_json::json!(hint));
        }
        if let Some(details) = &error.details {
            metadata.insert("errorDetails".into(), details.as_ref().clone());
        }
    }

    ToolResult::text(content, true, metadata)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_errors_keep_their_contract_error_codes() {
        let cases = [
            (
                ExtensionError::Draining {
                    extension_id: "extension-a".into(),
                },
                astrcode_extension_sdk::wire::WireErrorCode::ExtensionDraining.as_str(),
                None,
            ),
            (
                ExtensionError::Cancelled,
                astrcode_extension_sdk::wire::WireErrorCode::Cancelled.as_str(),
                None,
            ),
            (
                ExtensionError::InvalidInput {
                    code: astrcode_extension_sdk::wire::WireErrorCode::InvalidInput
                        .as_str()
                        .into(),
                    message: "bad input".into(),
                    hint: None,
                },
                astrcode_extension_sdk::wire::WireErrorCode::InvalidInput.as_str(),
                None,
            ),
            (
                ExtensionError::Host(
                    astrcode_extension_sdk::wire::protocol::ErrorPayload {
                        code: "future_worker_error".into(),
                        message: "worker failed".into(),
                        hint: None,
                        retryable: false,
                        details: Some(Box::new(serde_json::json!({ "revision": 3 }))),
                    }
                    .into(),
                ),
                "future_worker_error",
                Some(serde_json::json!({ "revision": 3 })),
            ),
        ];

        for (error, expected_code, expected_details) in cases {
            let result = extension_error_result("probe", "extension-a", error);
            assert_eq!(
                result.metadata.get("errorCode"),
                Some(&serde_json::json!(expected_code))
            );
            assert_eq!(
                result.metadata.get("errorDetails"),
                expected_details.as_ref()
            );
        }
    }

    #[test]
    fn normalize_workbench_view_stamps_owner_and_drops_undeclared_or_malformed() {
        use astrcode_extension_sdk::tool::{ToolWorkbenchViewRef, tool_metadata};

        let declared = BTreeSet::from(["plan".to_owned()]);

        let mut spoofed = ToolResult::success("ok").with_workbench_view(
            ToolWorkbenchViewRef::new("plan")
                .with_extension_id("other-extension")
                .with_label("Implementation Plan"),
        );
        normalize_workbench_view_metadata(&mut spoofed, "astrcode-mode", &declared);
        assert_eq!(
            spoofed.workbench_view(),
            Some(ToolWorkbenchViewRef {
                extension_id: Some("astrcode-mode".into()),
                view_id: "plan".into(),
                label: Some("Implementation Plan".into()),
            })
        );

        let mut undeclared = ToolResult::success("ok")
            .with_workbench_view(ToolWorkbenchViewRef::new("not-registered"));
        normalize_workbench_view_metadata(&mut undeclared, "astrcode-mode", &declared);
        assert!(
            !undeclared
                .metadata
                .contains_key(WORKBENCH_VIEW_METADATA_KEY)
        );

        let mut malformed = ToolResult::success("ok").with_metadata(tool_metadata([(
            WORKBENCH_VIEW_METADATA_KEY,
            serde_json::json!("bad-shape"),
        )]));
        normalize_workbench_view_metadata(&mut malformed, "astrcode-mode", &declared);
        assert!(!malformed.metadata.contains_key(WORKBENCH_VIEW_METADATA_KEY));
    }
}
