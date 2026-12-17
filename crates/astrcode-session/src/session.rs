//! Session 句柄 — 带存储能力的会话操作入口。

use std::sync::Arc;

use astrcode_core::{
    config::SessionModelOverride,
    event::{
        DurableEvent, DurableEventPayload, LiveEvent, LiveEventPayload, PersistedSystemPrompt,
    },
    hooks::{HookInput, LifecycleEvent, LifecyclePayload},
    tool::{
        SessionToolSelection, ToolResultArtifactError, ToolResultArtifactReader,
        ToolResultArtifactSlice,
    },
    types::*,
};
use astrcode_session_projection::SessionReadModel;
use astrcode_storage::{
    CompactSnapshotInput, StorageError, ToolResultArtifactInput, ToolResultArtifactRef,
};

use crate::{
    SessionEventPublishError, StoredEventReceipt, session_error::SessionError,
    session_runtime::SessionRuntimeState, session_runtime_services::SessionRuntimeServices,
    turn_context::hook_call_context_for_read_model,
};

/// 创建 session 所需的参数集合。
#[derive(Clone)]
pub struct SessionCreateParams {
    pub working_dir: String,
    pub model_id: String,
    pub model_override: Option<SessionModelOverride>,
    pub parent_session_id: Option<SessionId>,
    pub tool_selection: Option<SessionToolSelection>,
    pub source_extension: Option<String>,
    pub extra_system_prompt: Option<String>,
    /// 仅 fork 等需要精确继承 prompt 的创建路径设置；普通创建由 session 自行组装。
    pub initial_system_prompt: Option<PersistedSystemPrompt>,
    pub runtime: Arc<SessionRuntimeState>,
    pub runtime_services: Arc<SessionRuntimeServices>,
}

/// 会话句柄 — 带存储能力的会话操作入口。
///
/// 字段语义：
/// - `runtime`：按 sid 共享的进程内瞬态资源与有序事件写入入口。
/// - `runtime_services`：跨 session 共享的基础设施（LLM、扩展、上下文组装器、配置）。
///
/// `Clone` 是廉价的 Arc clone，可以自由复制。
#[derive(Clone)]
pub struct Session {
    pub(crate) runtime: Arc<SessionRuntimeState>,
    pub(crate) runtime_services: Arc<SessionRuntimeServices>,
}

impl Session {
    pub fn id(&self) -> &SessionId {
        self.runtime.session_id()
    }

    pub fn runtime(&self) -> &SessionRuntimeState {
        &self.runtime
    }

    pub(crate) fn runtime_services(&self) -> &SessionRuntimeServices {
        &self.runtime_services
    }

    pub async fn ensure_lifecycle_initialized(
        &self,
        event: LifecycleEvent,
    ) -> Result<(), SessionError> {
        self.runtime
            .ensure_lifecycle_initialized(|| self.emit_lifecycle(event))
            .await
    }

    pub(crate) async fn session_store_dir(
        &self,
    ) -> Result<Option<std::path::PathBuf>, SessionError> {
        Ok(self.runtime.store().session_store_dir(self.id()).await?)
    }
}

#[async_trait::async_trait]
impl ToolResultArtifactReader for Session {
    async fn read_tool_result_artifact(
        &self,
        _session_id: &SessionId,
        artifact_id: &str,
        byte_offset: usize,
        max_bytes: usize,
    ) -> Result<ToolResultArtifactSlice, ToolResultArtifactError> {
        self.runtime
            .store()
            .read_tool_result_artifact(self.id(), artifact_id, byte_offset, max_bytes)
            .await
            .map_err(|error| match error {
                StorageError::InvalidId(message) => ToolResultArtifactError::InvalidId(message),
                StorageError::Io(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
                    ToolResultArtifactError::InvalidRequest(error.to_string())
                },
                StorageError::NotFound(_) => {
                    ToolResultArtifactError::NotFound(artifact_id.to_owned())
                },
                StorageError::Unsupported(message) => ToolResultArtifactError::Unsupported(message),
                error => ToolResultArtifactError::Read(error.to_string()),
            })
    }
}

// ── Storage operations ──

impl Session {
    pub async fn read_model(&self) -> Result<Arc<SessionReadModel>, SessionError> {
        Ok(self.runtime.store().session_read_model(self.id()).await?)
    }

    pub(crate) async fn write_compact_snapshot(
        &self,
        snapshot: CompactSnapshotInput,
    ) -> Result<Option<String>, SessionError> {
        Ok(self
            .runtime
            .store()
            .write_compact_snapshot(self.id(), snapshot)
            .await?)
    }

    pub(crate) async fn write_tool_artifact(
        &self,
        artifact: ToolResultArtifactInput,
    ) -> Result<ToolResultArtifactRef, SessionError> {
        Ok(self
            .runtime
            .store()
            .write_tool_result_artifact(self.id(), artifact)
            .await?)
    }

    pub(crate) async fn write_session_blob(
        &self,
        bytes: Vec<u8>,
    ) -> Result<astrcode_core::blob::SessionBlobRef, SessionError> {
        Ok(self
            .runtime
            .store()
            .write_session_blob(self.id(), bytes)
            .await?)
    }

    pub(crate) async fn read_session_blob(&self, blob_id: &str) -> Result<Vec<u8>, SessionError> {
        Ok(self
            .runtime
            .store()
            .read_session_blob(self.id(), blob_id)
            .await?)
    }

    /// Externalize eligible attachments in `input` into `<session>/blobs/` before durable logging.
    pub async fn externalize_user_input(
        &self,
        input: astrcode_core::user_input::UserInput,
    ) -> Result<astrcode_core::user_input::UserInput, SessionError> {
        crate::session_blobs::externalize_user_input(self, input).await
    }

    /// Hydrate any blob-referenced attachments or image tool results for outbound LLM calls.
    pub(crate) async fn hydrate_messages_for_provider(
        &self,
        messages: Vec<Arc<astrcode_core::llm::LlmMessage>>,
    ) -> Result<Vec<Arc<astrcode_core::llm::LlmMessage>>, SessionError> {
        crate::session_blobs::hydrate_messages_for_provider(self, messages).await
    }

    /// Inspect `messages` and allocate a hydrated copy only when blob refs are present.
    pub(crate) async fn hydrate_messages_if_needed(
        &self,
        messages: &[Arc<astrcode_core::llm::LlmMessage>],
    ) -> Result<Option<Vec<Arc<astrcode_core::llm::LlmMessage>>>, SessionError> {
        crate::session_blobs::hydrate_messages_if_needed(self, messages).await
    }
}

// ── Event emission ──

impl Session {
    pub fn emit_live(&self, turn_id: Option<&TurnId>, payload: LiveEventPayload) {
        let event = LiveEvent::new(self.id().clone(), turn_id.cloned(), payload);
        if let Err(error) = self.runtime.event_sink().publish_live(event) {
            // best-effort 事件在 session 释放/关闭后到达属常态,不值得告警。
            if matches!(error, SessionEventPublishError::Closed) {
                tracing::debug!(
                    session_id = %self.id(),
                    "live event dropped after session event sink closed"
                );
                return;
            }
            tracing::warn!(
                session_id = %self.id(),
                %error,
                "failed to publish best-effort live event"
            );
        }
    }

    pub async fn emit_durable(
        &self,
        turn_id: Option<&TurnId>,
        payload: DurableEventPayload,
    ) -> Result<StoredEventReceipt, SessionError> {
        let event = DurableEvent::new(self.id().clone(), turn_id.cloned(), payload);
        Ok(self
            .runtime
            .event_sink()
            .append(self.runtime.store().clone(), event)
            .await?)
    }

    pub(crate) async fn emit_durable_batch(
        &self,
        turn_id: Option<&TurnId>,
        payloads: Vec<DurableEventPayload>,
    ) -> Result<Vec<StoredEventReceipt>, SessionError> {
        if payloads.is_empty() {
            return Ok(Vec::new());
        }
        let session_id = self.id();
        let events = payloads
            .into_iter()
            .map(|payload| DurableEvent::new(session_id.clone(), turn_id.cloned(), payload))
            .collect();
        Ok(self
            .runtime
            .event_sink()
            .append_batch(self.runtime.store().clone(), events)
            .await?)
    }

    pub(crate) async fn emit_durable_and_sync(
        &self,
        turn_id: Option<&TurnId>,
        payload: DurableEventPayload,
    ) -> Result<StoredEventReceipt, SessionError> {
        let event = DurableEvent::new(self.id().clone(), turn_id.cloned(), payload);
        Ok(self
            .runtime
            .event_sink()
            .append_and_sync(self.runtime.store().clone(), event)
            .await?)
    }

    pub(crate) async fn sync_durable_events(&self) -> Result<(), SessionError> {
        self.runtime
            .event_sink()
            .sync(self.runtime.store().clone(), self.id())
            .await?;
        Ok(())
    }

    pub async fn emit_lifecycle(&self, event: LifecycleEvent) -> Result<(), SessionError> {
        let model = self.read_model().await?;
        emit_lifecycle_for_read_model(
            &self.runtime_services,
            self.id(),
            &model,
            self.session_store_dir().await?,
            event,
        )
        .await
    }

    pub async fn emit_lifecycle_with_metadata(
        &self,
        event: LifecycleEvent,
        metadata: serde_json::Value,
    ) -> Result<(), SessionError> {
        let model = self.read_model().await?;
        let ctx = HookInput::new(
            hook_call_context_for_read_model(self.id(), &model, self.session_store_dir().await?),
            LifecyclePayload::new(None).with_metadata(metadata),
        );
        self.runtime_services
            .pin_extension_view()
            .await?
            .turn_hooks()
            .emit_lifecycle(event, ctx)
            .await?;
        Ok(())
    }

    /// 配置或清除会话级模型覆写；活跃 turn 保留已固定的不可变快照。
    pub async fn configure_model_override(
        &self,
        selection: Option<SessionModelOverride>,
    ) -> Result<bool, SessionError> {
        if self.read_model().await?.identity.model_override == selection {
            return Ok(false);
        }

        self.emit_durable(
            None,
            DurableEventPayload::SessionModelConfigured { selection },
        )
        .await?;
        Ok(true)
    }

    /// 配置后续 turn 使用的工具边界。
    ///
    /// 子 session 不能扩大父 session 当前边界；活跃 turn 保留已固定的不可变快照。
    pub async fn configure_tools(
        &self,
        requested: SessionToolSelection,
    ) -> Result<SessionToolSelection, SessionError> {
        let parent_session_id = self
            .read_model()
            .await?
            .identity
            .parent
            .as_ref()
            .map(|parent| parent.session_id.clone());
        let parent_selection = crate::session_lifecycle::resolve_parent_tool_selection(
            self.runtime.store().as_ref(),
            parent_session_id.as_ref(),
        )
        .await?;
        let tool_selection = SessionToolSelection::restrict(parent_selection.as_ref(), &requested);
        self.emit_durable(
            None,
            DurableEventPayload::SessionToolsConfigured {
                selection: tool_selection.clone(),
            },
        )
        .await?;
        Ok(tool_selection)
    }
}

/// 发射 session 生命周期事件，不要求构造完整 [`Session`]。
pub async fn emit_lifecycle_for_read_model(
    runtime_services: &SessionRuntimeServices,
    session_id: &SessionId,
    model: &SessionReadModel,
    session_store_dir: Option<std::path::PathBuf>,
    event: LifecycleEvent,
) -> Result<(), SessionError> {
    let ctx = HookInput::new(
        hook_call_context_for_read_model(session_id, model, session_store_dir),
        LifecyclePayload::new(None),
    );
    runtime_services
        .pin_extension_view()
        .await?
        .turn_hooks()
        .emit_lifecycle(event, ctx)
        .await?;
    Ok(())
}
