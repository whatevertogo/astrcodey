//! Turn 基础设施 — 事件通道、共享上下文、错误类型。

use std::sync::Arc;

use astrcode_core::{
    config::ModelSelection,
    hooks::{
        ExchangeSummary, HookInput, LifecycleEvent, LifecyclePayload, LlmErrorSummary,
        ProviderPayload, ProviderRequestErrorPayload, ProviderRequestId, RuntimeHookCallContext,
        RuntimeLifecycleContext, RuntimeProviderContext, RuntimeProviderRequestErrorContext,
    },
    llm::{ConfiguredModelInfo, LlmMessage, LlmProvider},
    runtime_ports::{RuntimePortError, TurnHooks},
    tool::ToolDefinition,
    types::*,
};
use astrcode_session_projection::SessionReadModel;
use tokio_util::sync::CancellationToken;
// ─── Turn event channel ──────────────────────────────────────────────────

/// Turn 内扩展/工具 → event bridge 的有界入口；背压显式返回，durable 由单 worker 保序。
pub(crate) type TurnEventTx = astrcode_core::event::EventSender;

/// 最佳努力生命周期钩子：失败只记录 warn，不中断主流程。
pub(crate) async fn emit_lifecycle_best_effort(
    extension_runner: &dyn TurnHooks,
    event: LifecycleEvent,
    ctx: RuntimeLifecycleContext,
) {
    if let Err(error) = extension_runner.emit_lifecycle(event.clone(), ctx).await {
        tracing::warn!(event = event.as_str(), error = %error, "lifecycle hook failed (best-effort)");
    }
}

// ─── SharedTurnContext ───────────────────────────────────────────────────

/// Session-level identifiers shared across all agent sub-objects.
///
/// 提供 `lifecycle_ctx` / `provider_ctx` 工厂方法，避免散落在 hook 调用点
/// 重复构造 LifecycleContext / ProviderContext。
#[derive(Clone)]
pub(crate) struct SharedTurnContext {
    pub(crate) session_id: SessionId,
    pub(crate) turn_id: TurnId,
    pub(crate) working_dir: String,
    pub(crate) model_selection: ModelSelection,
    pub(crate) llm_provider: Arc<dyn LlmProvider>,
    pub(crate) session_store_dir: Option<std::path::PathBuf>,
    /// 当前 turn 的事件 ingress（`TurnEventIngress` 在 `process_prompt` 期间注入）。
    pub(crate) turn_event_sender: Option<crate::turn_publish::TurnEventSender>,
    pub(crate) approval_mode: astrcode_core::permission::ApprovalMode,
    pub(crate) tool_selection: astrcode_core::tool::SessionToolSelection,
    pub(crate) permission_chain: std::sync::Arc<crate::permission::PermissionChain>,
    pub(crate) approval_history: std::sync::Arc<crate::permission::ApprovalHistoryStore>,
    pub(crate) cancellation_token: CancellationToken,
}

impl SharedTurnContext {
    /// Hook / 工具侧非阻塞事件入口；turn 外为 `None`。
    pub(crate) fn turn_event_tx(&self) -> Option<TurnEventTx> {
        self.turn_event_sender
            .as_ref()
            .map(|sender| sender.event_tx())
    }

    /// 构造扩展 lifecycle hook 的 ctx（携带当前 turn 取消令牌）。
    pub(crate) fn lifecycle_ctx(&self) -> RuntimeLifecycleContext {
        HookInput::new(self.hook_call_context(), LifecyclePayload::new(None))
    }

    /// 构造带结构化元数据的 lifecycle hook ctx。
    pub(crate) fn lifecycle_ctx_with_metadata(
        &self,
        metadata: serde_json::Value,
    ) -> RuntimeLifecycleContext {
        HookInput::new(
            self.hook_call_context(),
            LifecyclePayload::new(None).with_metadata(metadata),
        )
    }

    /// 构造终态清理用 lifecycle hook ctx（使用独立未取消的 token，避免 abort/turn 结束
    /// 立刻取消 `TurnAborted` / `TurnEnd` / `StepEnd` 及后台 `NonBlocking` hook）。
    pub(crate) fn cleanup_lifecycle_ctx(&self) -> RuntimeLifecycleContext {
        HookInput::new(
            self.cleanup_hook_call_context(),
            LifecyclePayload::new(None),
        )
    }

    pub(crate) fn cleanup_lifecycle_ctx_with_metadata(
        &self,
        metadata: serde_json::Value,
    ) -> RuntimeLifecycleContext {
        HookInput::new(
            self.cleanup_hook_call_context(),
            LifecyclePayload::new(None).with_metadata(metadata),
        )
    }

    /// 构造带当轮消息摘要的终态 lifecycle hook ctx（用于正常完成的 TurnEnd）。
    pub(crate) fn cleanup_lifecycle_ctx_with_exchange(
        &self,
        user_message: String,
        assistant_message: String,
        user_message_id: Option<MessageId>,
        assistant_message_id: Option<MessageId>,
    ) -> RuntimeLifecycleContext {
        HookInput::new(
            self.cleanup_hook_call_context(),
            LifecyclePayload::new(Some(ExchangeSummary {
                user_message,
                assistant_message,
                user_message_id,
                assistant_message_id,
            })),
        )
    }

    pub(crate) fn hook_call_context(&self) -> RuntimeHookCallContext {
        self.hook_call_context_with_cancellation(self.cancellation_token.clone())
    }

    fn cleanup_hook_call_context(&self) -> RuntimeHookCallContext {
        self.hook_call_context_with_cancellation(CancellationToken::new())
    }

    fn hook_call_context_with_cancellation(
        &self,
        cancellation: CancellationToken,
    ) -> RuntimeHookCallContext {
        RuntimeHookCallContext::new(
            self.session_id.to_string(),
            self.working_dir.clone(),
            self.model_selection.clone(),
            self.session_store_dir.clone(),
        )
        .with_event_tx(self.turn_event_tx())
        .with_llm_provider(Arc::clone(&self.llm_provider))
        .with_cancellation(cancellation)
        .with_turn_id(self.turn_id.to_string())
    }

    /// 构造 provider hook 的 ctx，附带本次 LLM 请求的 messages（共享
    /// `Arc`，零拷贝）与实际生效模型。
    pub(crate) fn provider_ctx_for_model(
        &self,
        request_id: ProviderRequestId,
        messages: Vec<Arc<LlmMessage>>,
        effective_model: ModelSelection,
    ) -> RuntimeProviderContext {
        HookInput::new(
            self.hook_call_context().with_model(effective_model),
            ProviderPayload::new(request_id, messages),
        )
    }

    pub(crate) fn provider_request_ctx(
        &self,
        request_id: ProviderRequestId,
        messages: Vec<Arc<LlmMessage>>,
        tools: Arc<[ToolDefinition]>,
        candidate_models: Vec<ConfiguredModelInfo>,
        max_output_tokens: Option<usize>,
    ) -> RuntimeProviderContext {
        HookInput::new(
            self.hook_call_context(),
            ProviderPayload::new(request_id, messages)
                .with_tools(tools)
                .with_candidate_models(candidate_models)
                .with_max_output_tokens(max_output_tokens),
        )
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn provider_request_error_ctx(
        &self,
        request_id: ProviderRequestId,
        attempt: u32,
        error: LlmErrorSummary,
        messages: Vec<Arc<LlmMessage>>,
        tools: Arc<[ToolDefinition]>,
        candidate_models: Vec<ConfiguredModelInfo>,
        effective_model: ModelSelection,
    ) -> RuntimeProviderRequestErrorContext {
        let mut ctx = HookInput::new(
            self.hook_call_context(),
            ProviderRequestErrorPayload::new(
                request_id,
                attempt,
                error,
                messages,
                tools,
                candidate_models,
            ),
        );
        ctx.replace_model(effective_model);
        ctx
    }
}

/// 为没有活跃工具管线的 session hook 构造最小调用上下文。
pub(crate) fn hook_call_context_for_read_model(
    session_id: &SessionId,
    model: &SessionReadModel,
    session_store_dir: Option<std::path::PathBuf>,
) -> RuntimeHookCallContext {
    let model_selection = match &model.identity.model_override {
        Some(override_ref) => ModelSelection {
            profile_name: override_ref.profile_name.clone(),
            model: override_ref.model_id.clone(),
            provider_kind: String::new(),
        },
        None => ModelSelection::simple(model.identity.model_id.clone()),
    };
    RuntimeHookCallContext::new(
        session_id.to_string(),
        model.identity.working_dir.clone(),
        model_selection,
        session_store_dir,
    )
}

// ─── TurnError ───────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
pub enum TurnError {
    #[error("{0}")]
    Llm(#[from] astrcode_core::llm::LlmError),
    #[error("Extension error: {0}")]
    Extension(#[from] RuntimePortError),
    #[error("{0}")]
    Session(#[from] crate::SessionError),
    #[error("tool approval registration error: {0}")]
    ApprovalRegistration(#[from] crate::ToolApprovalRegistrationError),
    #[error("approval history error: {0}")]
    ApprovalHistory(String),
    #[error("prompt is still too long after reactive compaction")]
    CompactExhausted,
    #[error("LLM stream ended unexpectedly")]
    StreamEndedUnexpectedly,
    #[error("turn aborted")]
    Aborted,
    #[error("input blocked by extension: {reason}")]
    InputBlocked { reason: String },
    #[error("provider blocked request: {reason}")]
    ProviderBlocked { reason: String },
    #[error("tool task join failed: {0}")]
    TaskJoin(#[from] tokio::task::JoinError),
    #[error("session model resolution failed: {0}")]
    ModelResolution(String),
    #[error("turn event ingress failed: {0}")]
    EventIngress(String),
}
