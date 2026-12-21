//! Session 生命周期与对话快照路由。

use astrcode_core::{
    blob::validate_blob_id, config::SessionModelTarget, hostpaths::expand_home_dir,
    tool::SessionToolSelection, types::SessionId, user_input::UserInput,
};
use astrcode_protocol::{
    http::{
        CommandCompletionItemDto, CommandCompletionRequest, CommandCompletionResponse,
        CommandInvokeRequest, CommandInvokeResponse, CompactSessionRequest, CompactSessionResponse,
        ConfigureSessionModelRequest, ConfigureSessionToolsRequest, ConfigureSessionToolsResponse,
        ConversationCursorDto, ConversationTimelineCursorDto, CreateSessionRequest,
        CreateSessionResponseDto, DeleteProjectResponseDto, PromptRequest, PromptSubmitResponse,
        SessionListItemDto, SessionListResponseDto, SessionModelResponseDto,
        SlashCommandListResponseDto, ToolApprovalRequest, ToolSelectionDto,
    },
    wire::PhaseDto,
};
use astrcode_runtime::session_command_contract::{
    CommandInvocation, CommandList, HandlerError, PromptSubmission,
};
use astrcode_session::compaction::ManualCompactionOutcome;
use astrcode_session_projection::SessionSummary;
use astrcode_storage::{SessionQuery, StorageError};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

use super::{
    super::{
        HttpState, bad_request_response,
        conversation_timeline::{
            ConfirmedSessionHead, ConversationTimelineError, DEFAULT_PAGE_ITEMS, MAX_PAGE_BYTES,
            MAX_PAGE_ITEMS, PageBudget, TimelineBlockJson, TimelineCursor,
        },
        handler_error_response, internal_error_response, not_found_response,
        projection::{
            fallback_session_title,
            snapshot::{conversation_state_to_dto, decorate_latest_raw_timeline_items},
        },
        session_read_error_response,
    },
    filesystem::{
        ensure_workspace_directory, resolve_display_path, resolve_existing_workspace_directory,
    },
};
use crate::protocol_mapping::{keybinding_to_dto, session_command_entry_to_dto};

const MAX_SESSION_LIST_LIMIT: usize = 500;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::http) struct ListSessionsParams {
    q: Option<String>,
    working_dir: Option<String>,
    parent_session_id: Option<String>,
    model_id: Option<String>,
    phase: Option<PhaseDto>,
    include_subagents: Option<bool>,
    limit: Option<usize>,
    offset: Option<usize>,
}

impl ListSessionsParams {
    fn into_session_query(self) -> SessionQuery {
        let text = non_empty_trimmed(self.q);
        let working_dir = self.working_dir.filter(|dir| !dir.is_empty());
        let parent_session_id =
            non_empty_trimmed(self.parent_session_id).map(|id| Some(SessionId::from(id)));
        let model_id = non_empty_trimmed(self.model_id);
        let phase = self.phase.map(Into::into);
        let include_subagents = self.include_subagents.unwrap_or(false);
        let limit = self.limit.map(|limit| limit.min(MAX_SESSION_LIST_LIMIT));
        let offset = self.offset.unwrap_or(0);

        SessionQuery {
            text,
            working_dir,
            parent_session_id,
            model_id,
            phase,
            include_subagents,
            limit,
            offset,
        }
    }
}

fn non_empty_trimmed(value: Option<String>) -> Option<String> {
    value.and_then(|raw| {
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::http) struct ListCommandsParams {
    working_dir: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::http) struct DeleteProjectParams {
    working_dir: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::http) struct ConversationItemsParams {
    before: Option<String>,
    limit: Option<usize>,
}

/// 与 `ConversationItemsPageResponseDto` 线缆格式完全一致，用于直接写出预序列化的历史块。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConversationItemsRawPageResponse {
    items: Vec<TimelineBlockJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    older_cursor: Option<ConversationTimelineCursorDto>,
    has_older: bool,
    snapshot_cursor: ConversationCursorDto,
}

pub(in crate::http) async fn create_session(
    State(state): State<HttpState>,
    Json(request): Json<CreateSessionRequest>,
) -> Response {
    let tool_selection = match request.tool_selection.map(map_tool_selection).transpose() {
        Ok(selection) => selection,
        Err(message) => return bad_request_response("invalid_tool_selection", message),
    };
    let working_dir = match request
        .working_dir
        .as_deref()
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
    {
        Some(explicit) => explicit.to_owned(),
        None => {
            let default_dir = state
                .app
                .runtime()
                .config_manager()
                .read_effective()
                .workspace
                .default_workspace_dir
                .clone();
            match ensure_workspace_directory(&default_dir).await {
                Ok(dir) => dir,
                Err(response) => return *response,
            }
        },
    };
    tracing::info!(working_dir = %working_dir, "POST /api/sessions — create_session");
    match state
        .app
        .session_commands()
        .create_session(working_dir, tool_selection)
        .await
    {
        Ok(session_id) => {
            tracing::info!(session_id = %session_id, "session created");
            Json(CreateSessionResponseDto {
                session_id: session_id.into_string(),
            })
            .into_response()
        },
        Err(error) => {
            tracing::error!(error = %error, "create_session failed");
            handler_error_response(error, "create_failed")
        },
    }
}

pub(in crate::http) async fn configure_session_tools(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
    Json(request): Json<ConfigureSessionToolsRequest>,
) -> Response {
    let selection = match map_tool_selection(request.selection) {
        Ok(selection) => selection,
        Err(message) => return bad_request_response("invalid_tool_selection", message),
    };
    match state
        .app
        .session_commands()
        .configure_tools(SessionId::from(session_id), selection)
        .await
    {
        Ok(effective) => Json(ConfigureSessionToolsResponse {
            selection: effective.into(),
        })
        .into_response(),
        Err(error) => handler_error_response(error, "configure_tools_failed"),
    }
}

pub(in crate::http) async fn get_session_model(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
) -> Response {
    let session_id = SessionId::from(session_id);
    match state
        .app
        .runtime()
        .session_manager()
        .read_model(&session_id)
        .await
    {
        Ok(snapshot) => {
            let info = state.app.runtime().config_manager().session_model_info(
                snapshot.identity.model_override.as_ref(),
                &snapshot.identity.model_id,
            );
            session_model_response(info)
        },
        Err(error) => session_read_error_response(error),
    }
}

pub(in crate::http) async fn configure_session_model(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
    Json(request): Json<ConfigureSessionModelRequest>,
) -> Response {
    let target = match SessionModelTarget::from_fields(
        request.inherit_default,
        request.profile_name.as_deref(),
        request.model_id.as_deref(),
        None,
    ) {
        Ok(target) => target,
        Err(message) => return bad_request_response("invalid_model_selection", message),
    };

    let session_id = SessionId::from(session_id);
    match state
        .app
        .session_commands()
        .configure_session_model(&session_id, target)
        .await
    {
        Ok(info) => session_model_response(info),
        Err(error) => handler_error_response(error, "configure_model_failed"),
    }
}

fn session_model_response(info: astrcode_runtime::config_manager::SessionModelInfo) -> Response {
    Json(SessionModelResponseDto {
        profile_name: info.profile_name,
        model_id: info.model_id,
        provider_kind: info.provider_kind,
        wire_format: info.wire_format.into(),
        is_override: info.is_override,
    })
    .into_response()
}

fn map_tool_selection(selection: ToolSelectionDto) -> Result<SessionToolSelection, String> {
    match selection {
        ToolSelectionDto::All { except } => Ok(SessionToolSelection::All {
            except: normalized_tool_names(except)?,
        }),
        ToolSelectionDto::Only { names } => Ok(SessionToolSelection::Only {
            names: normalized_tool_names(names)?,
        }),
    }
}

fn normalized_tool_names(names: Vec<String>) -> Result<Vec<String>, String> {
    astrcode_core::tool::validated_tool_names(names).map_err(|error| error.to_string())
}

async fn effective_default_workspace_dir(state: &HttpState) -> String {
    let default_dir = state
        .app
        .runtime()
        .config_manager()
        .read_effective()
        .workspace
        .default_workspace_dir
        .clone();
    resolve_display_path(&default_dir).await
}

pub(in crate::http) async fn list_sessions(
    State(state): State<HttpState>,
    Query(params): Query<ListSessionsParams>,
) -> Response {
    let default_workspace_dir = effective_default_workspace_dir(&state).await;
    let manager = state.app.runtime().session_manager();
    let query = params.into_session_query();
    match manager.query_catalog(&query).await {
        Ok(catalog) => Json(SessionListResponseDto {
            total_count: u32::try_from(catalog.total_count).unwrap_or(u32::MAX),
            has_more: catalog.has_more,
            sessions: catalog
                .summaries
                .into_iter()
                .map(|summary| summary_to_dto(summary, Some(default_workspace_dir.as_str())))
                .collect(),
            unsupported_log_count: catalog.unsupported_log_count,
            corrupt_log_count: catalog.corrupt_log_count,
        })
        .into_response(),
        Err(error) => internal_error_response("list_failed", error),
    }
}

pub(in crate::http) async fn conversation_state(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
) -> Response {
    let session_id = SessionId::from(session_id);
    match state
        .app
        .runtime()
        .session_manager()
        .read_model(&session_id)
        .await
    {
        Ok(snapshot) => {
            let default_workspace_dir = effective_default_workspace_dir(&state).await;
            let streaming = state.app.event_bus().streaming_snapshot(&session_id);
            Json(conversation_state_to_dto(
                &snapshot,
                streaming.as_ref(),
                Some(default_workspace_dir.as_str()),
            ))
            .into_response()
        },
        Err(error) => session_read_error_response(error),
    }
}

pub(in crate::http) async fn conversation_items(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
    Query(params): Query<ConversationItemsParams>,
) -> Response {
    let session_id = SessionId::from(session_id);
    let before = match params.before.map(TimelineCursor::parse).transpose() {
        Ok(cursor) => cursor,
        Err(error) => return bad_request_response("invalid_timeline_cursor", error),
    };
    let snapshot = match state
        .app
        .runtime()
        .session_manager()
        .read_model(&session_id)
        .await
    {
        Ok(snapshot) => snapshot,
        Err(error) => return session_read_error_response(error),
    };
    let budget = PageBudget {
        max_items: params
            .limit
            .unwrap_or(DEFAULT_PAGE_ITEMS)
            .clamp(1, MAX_PAGE_ITEMS),
        max_bytes: MAX_PAGE_BYTES,
    };
    let snapshot_cursor = ConversationCursorDto {
        value: snapshot.cursor(),
    };
    let pinned_head = ConfirmedSessionHead {
        confirmed_seq: snapshot.stats.last_seq,
        session_created_ns: snapshot.stats.created_at.as_nanosecond().to_string(),
    };

    let is_latest_page = before.is_none();
    let is_idle = snapshot.execution.unsettled_turn_id.is_none();
    let pending_tool_approvals = if is_latest_page {
        snapshot.execution.pending_tool_approvals.clone()
    } else {
        Default::default()
    };
    drop(snapshot);

    let mut page = match state
        .conversation_timeline
        .page_before_raw_at_head(&session_id, Some(&pinned_head), before.as_ref(), budget)
        .await
    {
        Ok(page) => page,
        Err(error) => return timeline_error_response(error),
    };
    if is_latest_page {
        decorate_latest_raw_timeline_items(&mut page.items, is_idle, &pending_tool_approvals);
    }

    Json(ConversationItemsRawPageResponse {
        items: page.items,
        older_cursor: page
            .older_cursor
            .map(|cursor| ConversationTimelineCursorDto {
                value: cursor.into_string(),
            }),
        has_older: page.has_older,
        snapshot_cursor,
    })
    .into_response()
}

fn timeline_error_response(error: ConversationTimelineError) -> Response {
    match error {
        ConversationTimelineError::InvalidCursor => bad_request_response(
            "invalid_timeline_cursor",
            "invalid conversation timeline cursor",
        ),
        ConversationTimelineError::Storage(error) => session_read_error_response(error.into()),
        error => internal_error_response("conversation_timeline_failed", error),
    }
}

pub(in crate::http) async fn get_session_blob(
    State(state): State<HttpState>,
    Path((session_id, blob_id)): Path<(String, String)>,
) -> Response {
    if let Err(reason) = validate_blob_id(&blob_id) {
        return bad_request_response("invalid_blob_id", reason);
    }
    let session_id = SessionId::from(session_id);
    match state
        .app
        .runtime()
        .event_store()
        .read_session_blob(&session_id, &blob_id)
        .await
    {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/octet-stream"),
                ),
                (
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                ),
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("private, max-age=31536000, immutable"),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(StorageError::NotFound(_)) => {
            not_found_response("session_not_found", "Session not found")
        },
        Err(StorageError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            not_found_response("blob_not_found", "Session blob not found")
        },
        Err(StorageError::InvalidId(message)) => bad_request_response("invalid_blob_id", message),
        Err(error) => {
            tracing::warn!(%session_id, %blob_id, %error, "failed to read session blob");
            internal_error_response("blob_read_failed", "Failed to read session blob")
        },
    }
}

pub(in crate::http) async fn inject_message(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
    Json(request): Json<PromptRequest>,
) -> Response {
    let input = user_input_from_prompt(request);
    tracing::info!(
        session_id = %session_id,
        text_len = input.text.len(),
        attachment_count = input.attachments.len(),
        "POST inject"
    );
    let session_id = SessionId::from(session_id);
    let result = state
        .app
        .session_commands()
        .inject_input(session_id.clone(), input)
        .await;
    match result {
        Ok(submission) => prompt_submission_response(session_id, submission, "inject started turn"),
        Err(HandlerError::NoActiveTurn) => {
            tracing::warn!(session_id = %session_id, "inject rejected: no active turn");
            handler_error_response(HandlerError::NoActiveTurn, "inject_failed")
        },
        Err(error) => {
            tracing::error!(session_id = %session_id, error = %error, "inject failed");
            handler_error_response(error, "inject_failed")
        },
    }
}

pub(in crate::http) async fn resolve_tool_approval(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
    Json(request): Json<ToolApprovalRequest>,
) -> Response {
    let session_id = SessionId::from(session_id);
    let result = state
        .app
        .session_commands()
        .resolve_tool_approval(&session_id, &request.call_id, request.decision.into())
        .await;
    tool_approval_response(&request.call_id, result)
}

fn tool_approval_response(call_id: &str, result: Result<bool, HandlerError>) -> Response {
    match result {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => not_found_response(
            "approval_not_pending",
            format!("no pending approval for call_id {call_id}"),
        ),
        Err(error) => handler_error_response(error, "approval_failed"),
    }
}

/// 在 HTTP 边界把 prompt 线缆请求映射为领域输入；附件校验与归一化在 service 层统一完成。
fn user_input_from_prompt(request: PromptRequest) -> UserInput {
    UserInput {
        text: request.text,
        attachments: request.attachments.into_iter().map(Into::into).collect(),
    }
}

fn prompt_submission_response(
    session_id: SessionId,
    submission: PromptSubmission,
    accepted_log: &'static str,
) -> Response {
    match submission {
        PromptSubmission::Accepted { turn_id } => {
            tracing::info!(session_id = %session_id, turn_id = %turn_id, "{accepted_log}");
            Json(PromptSubmitResponse::Accepted {
                session_id: session_id.into_string(),
                turn_id: turn_id.into_string(),
            })
            .into_response()
        },
        PromptSubmission::Handled { message } => Json(PromptSubmitResponse::Handled {
            session_id: session_id.into_string(),
            message,
        })
        .into_response(),
    }
}

pub(in crate::http) async fn submit_prompt(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
    Json(request): Json<PromptRequest>,
) -> Response {
    let input = user_input_from_prompt(request);
    tracing::info!(
        session_id = %session_id,
        text_len = input.text.len(),
        attachment_count = input.attachments.len(),
        "POST prompt submit"
    );
    let session_id = SessionId::from(session_id);
    let result = state
        .app
        .session_commands()
        .submit_input(session_id.clone(), input)
        .await;
    match result {
        Ok(submission) => prompt_submission_response(session_id, submission, "prompt accepted"),
        Err(HandlerError::TurnAlreadyRunning) => {
            tracing::warn!(session_id = %session_id, "prompt rejected: turn already running");
            handler_error_response(HandlerError::TurnAlreadyRunning, "prompt_failed")
        },
        Err(HandlerError::UnknownCommand(cmd)) => {
            tracing::warn!(session_id = %session_id, command = %cmd, "prompt rejected: unknown slash command");
            handler_error_response(HandlerError::UnknownCommand(cmd), "prompt_failed")
        },
        Err(error) => {
            tracing::error!(session_id = %session_id, error = %error, "prompt failed");
            handler_error_response(error, "prompt_failed")
        },
    }
}

pub(in crate::http) async fn invoke_command(
    State(state): State<HttpState>,
    Path((session_id, name)): Path<(String, String)>,
    Json(request): Json<CommandInvokeRequest>,
) -> Response {
    let session_id = SessionId::from(session_id);
    match state
        .app
        .session_commands()
        .invoke_named_command(session_id.clone(), name, request.arguments)
        .await
    {
        Ok(CommandInvocation::Display { content, is_error }) => {
            Json(CommandInvokeResponse::Display {
                session_id: session_id.into_string(),
                content,
                is_error,
            })
            .into_response()
        },
        Ok(CommandInvocation::Handled { message }) => Json(CommandInvokeResponse::Handled {
            session_id: session_id.into_string(),
            message,
        })
        .into_response(),
        Ok(CommandInvocation::Started { turn_id }) => Json(CommandInvokeResponse::Started {
            session_id: session_id.into_string(),
            turn_id: turn_id.into_string(),
        })
        .into_response(),
        Err(error) => handler_error_response(error, "command_execute_failed"),
    }
}

pub(in crate::http) async fn complete_command(
    State(state): State<HttpState>,
    Path((session_id, name)): Path<(String, String)>,
    Json(request): Json<CommandCompletionRequest>,
) -> Response {
    let session_id = SessionId::from(session_id);
    match state
        .app
        .session_commands()
        .complete_command(session_id, name, request.argument, request.cursor)
        .await
    {
        Ok(completions) => Json(CommandCompletionResponse {
            items: completions
                .items
                .into_iter()
                .map(|item| CommandCompletionItemDto {
                    label: item.label,
                    insert_text: item.insert_text,
                    detail: item.detail,
                })
                .collect(),
            truncated: completions.truncated,
        })
        .into_response(),
        Err(error) => handler_error_response(error, "command_complete_failed"),
    }
}

fn command_list_to_dto(command_list: CommandList) -> SlashCommandListResponseDto {
    SlashCommandListResponseDto {
        commands: command_list
            .commands
            .into_iter()
            .map(session_command_entry_to_dto)
            .collect(),
        keybindings: command_list
            .keybindings
            .into_iter()
            .map(keybinding_to_dto)
            .collect(),
    }
}

pub(in crate::http) async fn list_commands(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
) -> Response {
    let session_id = SessionId::from(session_id);
    match state
        .app
        .session_commands()
        .command_list(&session_id, false)
        .await
    {
        Ok(command_list) => Json(command_list_to_dto(command_list)).into_response(),
        Err(error) => handler_error_response(error, "command_list_failed"),
    }
}

pub(in crate::http) async fn list_commands_for_working_dir(
    State(state): State<HttpState>,
    Query(params): Query<ListCommandsParams>,
) -> Response {
    let working_dir = match non_empty_trimmed(params.working_dir) {
        Some(raw) => {
            if raw.contains('\0') {
                return bad_request_response(
                    "invalid_workspace_dir",
                    "workingDir must not contain NUL",
                );
            }
            let expanded = expand_home_dir(&raw);
            if !expanded.is_absolute() {
                return bad_request_response(
                    "invalid_workspace_dir",
                    "workingDir must be an absolute path",
                );
            }
            match resolve_existing_workspace_directory(&expanded).await {
                Ok(dir) => dir,
                Err(response) => return *response,
            }
        },
        None => {
            let default_dir = state
                .app
                .runtime()
                .config_manager()
                .read_effective()
                .workspace
                .default_workspace_dir
                .clone();
            if let Ok(meta) = tokio::fs::metadata(&default_dir).await
                && !meta.is_dir()
            {
                return bad_request_response(
                    "invalid_workspace_dir",
                    format!(
                        "workspace path `{}` is not a directory",
                        default_dir.display()
                    ),
                );
            }
            resolve_display_path(&default_dir).await
        },
    };
    let command_list = state
        .app
        .session_commands()
        .command_list_for_working_dir(&working_dir, false)
        .await;
    Json(command_list_to_dto(command_list)).into_response()
}

pub(in crate::http) async fn compact_session(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
    Json(request): Json<CompactSessionRequest>,
) -> Response {
    let session_id = SessionId::from(session_id);
    match state
        .app
        .session_commands()
        .compact_session(&session_id, request.keep_recent_turns)
        .await
    {
        Ok(ManualCompactionOutcome::Compacted { messages_removed }) => {
            Json(CompactSessionResponse {
                compacted: true,
                message: format!("compact completed; {messages_removed} messages removed"),
            })
            .into_response()
        },
        Ok(ManualCompactionOutcome::Skipped { message }) => Json(CompactSessionResponse {
            compacted: false,
            message,
        })
        .into_response(),
        Err(error) => handler_error_response(error, "compact_failed"),
    }
}

pub(in crate::http) async fn abort_session(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
) -> Response {
    let session_id = SessionId::from(session_id);
    match state
        .app
        .session_commands()
        .abort_session(&session_id)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => handler_error_response(error, "abort_failed"),
    }
}

pub(in crate::http) async fn delete_session(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
) -> Response {
    let session_id = SessionId::from(session_id);
    match state
        .app
        .session_commands()
        .delete_session(&session_id)
        .await
    {
        Ok(()) => {
            state
                .conversation_timeline
                .invalidate_session(&session_id)
                .await;
            StatusCode::NO_CONTENT.into_response()
        },
        Err(error) => handler_error_response(error, "delete_failed"),
    }
}

pub(in crate::http) async fn fork_session(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
    Json(request): Json<astrcode_protocol::http::ForkSessionRequest>,
) -> Response {
    tracing::info!(session_id = %session_id, "POST fork session");
    let source_id = SessionId::from(session_id);
    let at_cursor = request.storage_seq.map(|seq| seq.to_string());
    match state
        .app
        .session_commands()
        .fork_session(source_id, at_cursor)
        .await
    {
        Ok(new_session_id) => Json(CreateSessionResponseDto {
            session_id: new_session_id.into_string(),
        })
        .into_response(),
        Err(error) => {
            tracing::error!(error = %error, "fork_session failed");
            handler_error_response(error, "fork_failed")
        },
    }
}

pub(in crate::http) async fn delete_project(
    State(state): State<HttpState>,
    Query(params): Query<DeleteProjectParams>,
) -> Response {
    let project_session_ids: Vec<SessionId> = state
        .app
        .runtime()
        .session_manager()
        .query_catalog(&SessionQuery {
            working_dir: Some(params.working_dir.clone()),
            include_subagents: true,
            ..SessionQuery::default()
        })
        .await
        .map(|catalog| {
            catalog
                .summaries
                .into_iter()
                .map(|summary| summary.session_id)
                .collect()
        })
        .unwrap_or_default();

    match state
        .app
        .session_commands()
        .delete_project(&params.working_dir)
        .await
    {
        Ok(deleted_count) => {
            for session_id in &project_session_ids {
                state
                    .conversation_timeline
                    .invalidate_session(session_id)
                    .await;
            }
            Json(DeleteProjectResponseDto { deleted_count }).into_response()
        },
        Err(error) => handler_error_response(error, "delete_failed"),
    }
}

fn summary_to_dto(
    summary: SessionSummary,
    default_workspace_dir: Option<&str>,
) -> SessionListItemDto {
    let title = summary
        .first_user_message
        .clone()
        .unwrap_or_else(|| fallback_session_title(&summary.working_dir, default_workspace_dir));
    SessionListItemDto {
        session_id: summary.session_id.into_string(),
        working_dir: summary.working_dir,
        title,
        created_at: summary.created_at,
        updated_at: summary.updated_at,
        phase: summary.phase.into(),
        first_user_message: summary.first_user_message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_sessions_params_maps_filters_and_normalizes_blank_query() {
        assert_eq!(
            ListSessionsParams::default().into_session_query(),
            SessionQuery::default()
        );
        assert_eq!(
            ListSessionsParams {
                q: Some("   ".into()),
                working_dir: Some(String::new()),
                parent_session_id: Some(" ".into()),
                model_id: Some(String::new()),
                include_subagents: Some(false),
                offset: Some(0),
                ..ListSessionsParams::default()
            }
            .into_session_query(),
            SessionQuery::default()
        );

        let query = ListSessionsParams {
            q: Some("  sqlite 索引 ".into()),
            working_dir: Some("/repo-a".into()),
            parent_session_id: Some("root-1".into()),
            model_id: Some("gpt-5".into()),
            phase: Some(PhaseDto::CallingTool),
            include_subagents: Some(true),
            limit: Some(9_999),
            offset: Some(10),
        }
        .into_session_query();
        assert_eq!(query.text.as_deref(), Some("sqlite 索引"));
        assert_eq!(query.working_dir.as_deref(), Some("/repo-a"));
        assert_eq!(
            query.parent_session_id,
            Some(Some(SessionId::new("root-1")))
        );
        assert_eq!(query.model_id.as_deref(), Some("gpt-5"));
        assert_eq!(query.phase, Some(astrcode_core::event::Phase::CallingTool));
        assert!(query.include_subagents);
        assert_eq!(query.limit, Some(MAX_SESSION_LIST_LIMIT));
        assert_eq!(query.offset, 10);
    }

    #[test]
    fn approval_errors_preserve_not_found_and_busy_statuses() {
        assert_eq!(
            tool_approval_response("call-1", Ok(false)).status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            tool_approval_response(
                "call-1",
                Err(HandlerError::SessionNotFound("missing".into()))
            )
            .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            tool_approval_response(
                "call-1",
                Err(HandlerError::ApprovalUnavailable("dropped".into()))
            )
            .status(),
            StatusCode::CONFLICT
        );
    }
}
