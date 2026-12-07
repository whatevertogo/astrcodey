//! Session history, control, and inspection capabilities.

mod control;
mod history;
mod root;

use std::sync::Arc;

use astrcode_core::{
    config::{SessionModelOverride, SessionModelTarget},
    event::Phase,
    llm::TranscriptMessageOrigin,
    tool::{
        SessionHandle, SessionLifecycleState, SessionOperations, SessionState,
        SessionToolSelection, SubmitTurnResult,
    },
};
use astrcode_extension_sdk::{
    host::{
        HostConfigureSessionModelRequest, HostOperation,
        internal::{HostOperationGroup, operations},
    },
    wire::{
        ErrorPayload, WireErrorCode,
        session::{
            HostCreateSessionOutput, HostSessionStateOutput, HostSubmitTurnOutput,
            SessionLifecycleStateDto, SessionMessageOriginDto, SessionPhaseDto,
            SessionToolSelectionDto,
        },
    },
};
use astrcode_storage::{EventReader, SessionReader, StorageError};

use super::{HostPayload, InvokeContext, backend_unavailable, route_ops, session_inspect};

pub(super) struct SessionGroup {
    event_reader: Option<Arc<dyn EventReader>>,
    session_reader: Option<Arc<dyn SessionReader>>,
}

impl SessionGroup {
    pub(super) fn new(
        event_reader: Option<Arc<dyn EventReader>>,
        session_reader: Option<Arc<dyn SessionReader>>,
    ) -> Self {
        Self {
            event_reader,
            session_reader,
        }
    }

    pub(super) async fn invoke(
        &self,
        operation: HostOperation,
        input: HostPayload,
        ctx: &InvokeContext,
    ) -> Result<HostPayload, ErrorPayload> {
        // Session operations vary widely in state size; boxing the selected branch avoids one
        // oversized enum-like future for the entire surface.
        route_ops!(
            boxed: operation,
            input,
            HostOperationGroup::Session,
            SessionReadEvents => operations::SessionReadEvents => |request| {
                self.read_events(operation, request, ctx)
            },
            SessionRootCreate => operations::SessionRootCreate => |request| {
                root::create_root_session(operation, request, ctx)
            },
            SessionRootState => operations::SessionRootState => |request| {
                self.root_session_state(request, ctx)
            },
            SessionRootSubmitTurn => operations::SessionRootSubmitTurn => |request| {
                self.submit_root_turn(request, ctx)
            },
            SessionRootDispose => operations::SessionRootDispose => |request| {
                self.dispose_root_session(request, ctx)
            },
            SessionRootFork => operations::SessionRootFork => |request| {
                self.fork_root_session(request, ctx)
            },
            SessionRootConfigureModel => operations::SessionRootConfigureModel => |request| {
                self.configure_root_session_model(request, ctx)
            },
            SessionControlCreate => operations::SessionControlCreate => |request| {
                control::create_session(operation, request, ctx)
            },
            SessionControlConfigureTools => operations::SessionControlConfigureTools => |request| {
                control::configure_tools(operation, request, ctx)
            },
            SessionControlConfigureModel => operations::SessionControlConfigureModel => |request| {
                control::configure_session_model(operation, request, ctx)
            },
            SessionControlSubmitTurn => operations::SessionControlSubmitTurn => |request| {
                control::submit_turn(operation, request, ctx)
            },
            SessionControlInterruptAndSubmit => operations::SessionControlInterruptAndSubmit => |request| {
                control::interrupt_and_submit(operation, request, ctx)
            },
            SessionControlInjectOrStart => operations::SessionControlInjectOrStart => |request| {
                control::inject_input(operation, request, ctx)
            },
            SessionControlQueueOrStart => operations::SessionControlQueueOrStart => |request| {
                control::queue_or_start_input(operation, request, ctx)
            },
            SessionControlDeferContext => operations::SessionControlDeferContext => |request| {
                control::defer_context(operation, request, ctx)
            },
            SessionControlCancelTurn => operations::SessionControlCancelTurn => |request| {
                control::cancel_turn(operation, request, ctx)
            },
            SessionControlExecutionView => operations::SessionControlExecutionView => |request| {
                control::execution_view(operation, request, ctx)
            },
            SessionControlDispose => operations::SessionControlDispose => |request| {
                control::dispose_session(operation, request, ctx)
            },
            SessionControlReactivate => operations::SessionControlReactivate => |request| {
                control::reactivate_session(operation, request, ctx)
            },
            SessionControlState => operations::SessionControlState => |request| {
                control::session_state(operation, request, ctx)
            },
            SessionHistoryList => operations::SessionHistoryList => |_| {
                self.history_list(operation, ctx)
            },
            SessionHistoryProviderMessages => operations::SessionHistoryProviderMessages => |request| {
                self.history_provider_messages(operation, request, ctx)
            },
            SessionHistorySnapshot => operations::SessionHistorySnapshot => |request| {
                self.history_snapshot(operation, request, ctx)
            },
            SessionHistoryTokenUsage => operations::SessionHistoryTokenUsage => |request| {
                self.history_token_usage(operation, request, ctx)
            },
            SessionHistoryTranscript => operations::SessionHistoryTranscript => |request| {
                self.history_transcript(operation, request, ctx)
            },
            SessionInspectList => operations::SessionInspectList => |_| async move {
                let reader = self.session_reader()?;
                session_inspect::list(operation, reader).await
            },
            SessionInspectSnapshot => operations::SessionInspectSnapshot => |request| async move {
                let reader = self.session_reader()?;
                session_inspect::snapshot(
                    operation,
                    reader,
                    astrcode_core::types::SessionId::new(request.session_id),
                )
                .await
            },
            SessionInspectReadModel => operations::SessionInspectReadModel => |request| async move {
                let reader = self.session_reader()?;
                session_inspect::read_model(
                    operation,
                    reader,
                    astrcode_core::types::SessionId::new(request.session_id),
                )
                .await
            },
            SessionInspectProviderMessages => operations::SessionInspectProviderMessages => |request| async move {
                let reader = self.session_reader()?;
                session_inspect::provider_messages(
                    operation,
                    reader,
                    astrcode_core::types::SessionId::new(request.session_id),
                )
                .await
            },
        )
    }

    pub(super) fn has_event_reader(&self) -> bool {
        self.event_reader.is_some()
    }

    pub(super) fn has_session_reader(&self) -> bool {
        self.session_reader.is_some()
    }

    pub(super) fn session_reader(&self) -> Result<Arc<dyn SessionReader>, ErrorPayload> {
        self.session_reader
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| backend_unavailable("session_read not configured"))
    }
}

pub(in crate::host_router) fn message_origin_dto(
    origin: TranscriptMessageOrigin,
) -> SessionMessageOriginDto {
    match origin {
        TranscriptMessageOrigin::TurnAborted => SessionMessageOriginDto::TurnAborted,
        TranscriptMessageOrigin::ToolCallFailed => SessionMessageOriginDto::ToolCallFailed,
        TranscriptMessageOrigin::ToolCallCancelled => SessionMessageOriginDto::ToolCallCancelled,
        TranscriptMessageOrigin::ToolCallInterrupted => {
            SessionMessageOriginDto::ToolCallInterrupted
        },
        TranscriptMessageOrigin::AssistantFailed => SessionMessageOriginDto::AssistantFailed,
        TranscriptMessageOrigin::AssistantCancelled => SessionMessageOriginDto::AssistantCancelled,
    }
}

pub(in crate::host_router) fn phase_output(phase: Phase) -> SessionPhaseDto {
    match phase {
        Phase::Idle => SessionPhaseDto::Idle,
        Phase::Thinking => SessionPhaseDto::Thinking,
        Phase::Streaming => SessionPhaseDto::Streaming,
        Phase::CallingTool => SessionPhaseDto::CallingTool,
        Phase::Compacting => SessionPhaseDto::Compacting,
        Phase::Error => SessionPhaseDto::Error,
    }
}

/// 只读会话 API 的 StorageError 映射：身份与能力类错误保持稳定码，其余读失败
/// 统一为 `read_failed`（可重试）。
fn storage_read_error(error: StorageError) -> ErrorPayload {
    match error {
        StorageError::InvalidId(message) => ErrorPayload::new(WireErrorCode::InvalidInput, message),
        StorageError::NotFound(session_id) => ErrorPayload::new(
            WireErrorCode::SessionNotFound,
            format!("session not found: {session_id}"),
        ),
        StorageError::Unsupported(message) => {
            ErrorPayload::new(WireErrorCode::Unsupported, message)
        },
        error => ErrorPayload::new(WireErrorCode::ReadFailed, error.to_string()).retryable(true),
    }
}

/// handler 上下文里 `wait_for_result` 会与 admission permit 形成互等:handler 持有 permit
/// (Sequential 模式占满该扩展全部 permit),而被等待的 turn 可能需要回调本扩展的 hook/tool
/// (需要 ≥1 个 permit)。后台调用（无父调用，`on_peer_io_thread == false`）不持有 permit,
/// 允许同步等待。两种 submit 入口共用该检查。
fn reject_wait_for_result_on_peer_thread(
    wait_for_result: bool,
    ctx: &InvokeContext,
) -> Result<(), ErrorPayload> {
    if ctx.on_peer_io_thread && wait_for_result {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidRequest,
            "wait_for_result cannot be used from peer synchronous host invokes (deadlock risk); \
             set wait_for_result to false",
        ));
    }
    Ok(())
}

fn required_session_ops(ctx: &InvokeContext) -> Result<&dyn SessionOperations, ErrorPayload> {
    ctx.session_ops
        .as_deref()
        .ok_or_else(|| backend_unavailable("session_ops not available"))
}

fn required_session_ops_arc(
    ctx: &InvokeContext,
) -> Result<Arc<dyn SessionOperations>, ErrorPayload> {
    ctx.session_ops
        .clone()
        .ok_or_else(|| backend_unavailable("session_ops not available"))
}

fn map_configure_model_target(
    request: &HostConfigureSessionModelRequest,
) -> Result<SessionModelTarget, ErrorPayload> {
    let profile = request
        .profile_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let model = request
        .model_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let preference = request
        .model_preference
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());

    if request.inherit_default {
        if profile.is_some() || model.is_some() || preference.is_some() {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                "inherit_default cannot be combined with explicit model selection fields",
            ));
        }
        return Ok(SessionModelTarget::InheritDefault);
    }

    match (profile, model, preference) {
        (Some(profile_name), Some(model_id), None) => {
            Ok(SessionModelTarget::Explicit(SessionModelOverride {
                profile_name: profile_name.to_owned(),
                model_id: model_id.to_owned(),
            }))
        },
        (None, None, Some(pref)) => Ok(SessionModelTarget::Preference(pref.to_owned())),
        (None, Some(model_id), None) => Ok(SessionModelTarget::Preference(model_id.to_owned())),
        _ => Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            "specify profile_name + model_id, model_preference, or inherit_default = true",
        )),
    }
}

fn map_tool_selection(
    selection: SessionToolSelectionDto,
    field: &str,
) -> Result<SessionToolSelection, ErrorPayload> {
    match selection {
        SessionToolSelectionDto::All { except } => Ok(SessionToolSelection::All {
            except: validated_tool_names(except, &format!("{field}.except"))?,
        }),
        SessionToolSelectionDto::Only { names } => Ok(SessionToolSelection::Only {
            names: validated_tool_names(names, &format!("{field}.names"))?,
        }),
    }
}

fn validated_tool_names(tools: Vec<String>, field: &str) -> Result<Vec<String>, ErrorPayload> {
    astrcode_core::tool::validated_tool_names(tools).map_err(|_| {
        ErrorPayload::new(
            WireErrorCode::InvalidInput,
            format!("{field} must contain non-empty strings"),
        )
    })
}

fn create_session_output(handle: SessionHandle) -> HostCreateSessionOutput {
    HostCreateSessionOutput {
        session_id: handle.session_id,
    }
}

fn submit_turn_output(result: SubmitTurnResult) -> HostSubmitTurnOutput {
    match result {
        SubmitTurnResult::Completed { content } => HostSubmitTurnOutput::Completed { content },
        SubmitTurnResult::Backgrounded {
            task_id,
            session_id,
        } => HostSubmitTurnOutput::Backgrounded {
            task_id,
            session_id,
        },
    }
}

fn session_state_output(state: SessionState) -> HostSessionStateOutput {
    HostSessionStateOutput {
        lifecycle: match state.lifecycle {
            SessionLifecycleState::Active => SessionLifecycleStateDto::Active,
            SessionLifecycleState::Recycled => SessionLifecycleStateDto::Recycled,
        },
        phase: phase_output(state.phase),
        active_turn_id: state.active_turn_id,
        queued_inputs: state.queued_inputs,
        message_count: state.message_count,
    }
}
