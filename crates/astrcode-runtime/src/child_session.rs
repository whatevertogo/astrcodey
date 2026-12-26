//! 子 agent session 的无状态领域逻辑：访问谱系校验、派生与 fork 前缀裁剪、父子关系事件、
//! 后台完成通知格式化与错误映射。
//!
//! 子会话 turn 的执行、收口、父级终态持久化、回收与通知全部由 [`crate::turn_scheduler`] 的
//! 唯一 `TurnOwner` 驱动，本模块不维护任何运行时并发状态或后台任务。

use std::{collections::HashSet, sync::Arc};

use astrcode_core::{
    event::DurableEventPayload,
    tool::{CreateSessionRequest, SessionApiError},
    types::SessionId,
};
use astrcode_session_projection::{
    AgentSessionLinkView, AgentSessionStatus, SessionReadModel,
    session_lineage::{ParentChainWalkError, collect_parent_chain},
};

use crate::{
    delivery_gates::SessionOperationGuard,
    session_manager::{SessionManager, SessionManagerError},
    turn_scheduler::TurnScheduleError,
};

const AGENT_NOTIFICATION_OUTPUT_MAX_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildCleanup {
    Recycle,
    Keep,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChildTurnOutcome {
    Completed { output: String },
    Failed { error: String },
    Aborted,
}

#[derive(Clone, Copy)]
enum SessionAccessScope {
    Active,
    ActiveOrRecycled,
}

enum ChildRelationUpdate {
    Completed {
        child_session_id: SessionId,
        summary: String,
    },
    Failed {
        child_session_id: SessionId,
        error: String,
    },
    Recycled {
        child_session_id: SessionId,
    },
}

impl ChildRelationUpdate {
    fn child_session_id(&self) -> &SessionId {
        match self {
            Self::Completed {
                child_session_id, ..
            }
            | Self::Failed {
                child_session_id, ..
            }
            | Self::Recycled { child_session_id } => child_session_id,
        }
    }

    fn expected(&self) -> &'static str {
        match self {
            Self::Completed { .. } => "completed",
            Self::Failed { .. } => "failed",
            Self::Recycled { .. } => "recycled",
        }
    }

    fn is_applied(&self, link: Option<&AgentSessionLinkView>) -> bool {
        match (self, link) {
            (Self::Completed { summary, .. }, Some(link)) => {
                link.status == AgentSessionStatus::Completed
                    && link.summary.as_ref() == Some(summary)
            },
            (Self::Failed { error, .. }, Some(link)) => {
                link.status == AgentSessionStatus::Failed && link.error.as_ref() == Some(error)
            },
            (Self::Recycled { .. }, None) => true,
            _ => false,
        }
    }

    fn can_apply(&self, link: Option<&AgentSessionLinkView>) -> bool {
        match self {
            Self::Completed { .. } | Self::Failed { .. } => {
                link.is_some_and(|link| link.status == AgentSessionStatus::Running)
            },
            Self::Recycled { .. } => link.is_some(),
        }
    }

    fn into_payload(self) -> DurableEventPayload {
        match self {
            Self::Completed {
                child_session_id,
                summary,
            } => astrcode_session::payload::agent_session_completed_payload(
                child_session_id,
                summary,
            ),
            Self::Failed {
                child_session_id,
                error,
            } => astrcode_session::payload::agent_session_failed_payload(child_session_id, error),
            Self::Recycled { child_session_id } => {
                DurableEventPayload::AgentSessionRecycled { child_session_id }
            },
        }
    }
}

pub(crate) async fn verify_access(
    session_manager: &SessionManager,
    caller: &SessionId,
    target: &SessionId,
) -> Result<(), SessionApiError> {
    verify_access_in_scope(session_manager, caller, target, SessionAccessScope::Active).await
}

pub(crate) async fn verify_restore_access(
    session_manager: &SessionManager,
    caller: &SessionId,
    target: &SessionId,
) -> Result<(), SessionApiError> {
    verify_access_in_scope(
        session_manager,
        caller,
        target,
        SessionAccessScope::ActiveOrRecycled,
    )
    .await
}

async fn verify_access_in_scope(
    session_manager: &SessionManager,
    caller: &SessionId,
    target: &SessionId,
    scope: SessionAccessScope,
) -> Result<(), SessionApiError> {
    if caller == target {
        return Ok(());
    }
    let chain = collect_parent_chain(target, |current: SessionId| async move {
        let model = read_access_model(session_manager, &current, scope).await?;
        Ok(model
            .identity
            .parent
            .as_ref()
            .map(|parent| parent.session_id.clone()))
    })
    .await
    .map_err(parent_chain_walk_api_error)?;
    if chain[1..].contains(caller) {
        Ok(())
    } else {
        Err(SessionApiError::PermissionDenied(format!(
            "session {target} is not a descendant of {caller}"
        )))
    }
}

async fn read_access_model(
    session_manager: &SessionManager,
    session_id: &SessionId,
    scope: SessionAccessScope,
) -> Result<Arc<SessionReadModel>, SessionApiError> {
    match session_manager.read_model(session_id).await {
        Ok(model) => Ok(model),
        Err(error) if error.is_not_found() => match scope {
            SessionAccessScope::Active => Err(SessionApiError::NotFound(error.to_string())),
            SessionAccessScope::ActiveOrRecycled => session_manager
                .read_recycled_model(session_id)
                .await
                .map_err(map_session_storage_error),
        },
        Err(error) => Err(map_session_storage_error(error)),
    }
}

async fn session_depth(
    session_manager: &SessionManager,
    session_id: &SessionId,
) -> Result<usize, SessionApiError> {
    let chain = collect_parent_chain(session_id, |current: SessionId| async move {
        let model = session_manager
            .read_model(&current)
            .await
            .map_err(SessionApiError::internal)?;
        Ok(model
            .identity
            .parent
            .as_ref()
            .map(|parent| parent.session_id.clone()))
    })
    .await
    .map_err(parent_chain_walk_api_error)?;
    Ok(chain.len() - 1)
}

pub(crate) async fn spawn_child(
    session_manager: &SessionManager,
    parent_operation: SessionOperationGuard,
    request: CreateSessionRequest,
) -> Result<astrcode_session::Session, SessionApiError> {
    let parent_session_id = parent_operation.session_id().clone();
    let parent_session = session_manager
        .open(parent_session_id.clone())
        .await
        .map_err(|error| {
            if error.is_not_found() {
                SessionApiError::NotFound(format!("parent: {error}"))
            } else {
                map_session_storage_error(error)
            }
        })?;

    let depth = session_depth(session_manager, &parent_session_id).await?;
    let max_depth = session_manager.max_agent_depth();
    if depth >= max_depth {
        return Err(SessionApiError::MaxDepthExceeded {
            current: depth,
            max: max_depth,
        });
    }

    let parent_model = parent_session
        .read_model()
        .await
        .map_err(SessionApiError::internal)?;

    let working_dir = match request
        .working_dir
        .as_deref()
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
    {
        Some(dir) => {
            let dir_owned = dir.to_owned();
            let probe_dir = dir_owned.clone();
            let is_dir =
                tokio::task::spawn_blocking(move || std::path::Path::new(&probe_dir).is_dir())
                    .await
                    .map_err(|error| {
                        SessionApiError::internal_msg(format!(
                            "child working_dir check task failed: {error}"
                        ))
                    })?;
            if !is_dir {
                return Err(SessionApiError::InvalidInput(format!(
                    "child working_dir does not exist or is not a directory: {dir_owned}"
                )));
            }
            dir_owned
        },
        None => parent_model.identity.working_dir.clone(),
    };
    let (model_id, model_override) = match request
        .model_preference
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty() && *m != "inherit")
    {
        Some(preference) => {
            let resolved = session_manager
                .runtime_services()
                .resolve_model_preference(preference)
                .map_err(SessionApiError::InvalidInput)?;
            (resolved.model_id.clone(), Some(resolved))
        },
        None => (
            parent_model.identity.model_id.clone(),
            parent_model.identity.model_override.clone(),
        ),
    };
    let (initial_system_prompt, fork_seed) = if request.fork_context {
        let fork_messages = completed_fork_prefix(&parent_model.model_context.messages);
        let same_env = working_dir == parent_model.identity.working_dir
            && model_id == parent_model.identity.model_id;
        let inherited_prompt = same_env.then(|| astrcode_core::event::PersistedSystemPrompt {
            prompt: parent_model.system_prompt.prompt.clone(),
            extra_system_prompt: parent_model.system_prompt.extra.clone(),
            source: if fork_messages.is_empty() {
                astrcode_core::event::SystemPromptSource::Native
            } else {
                astrcode_core::event::SystemPromptSource::Inherited
            },
        });
        let input_token_anchor = if same_env
            && fork_messages.len() == parent_model.model_context.messages.len()
            && parent_model.model_context.usage_deferred_tool_count
                == parent_model.model_context.activated_deferred_tools.len()
        {
            parent_model.model_context.usage.clone()
        } else {
            None
        };
        let seed = (!fork_messages.is_empty()).then(|| astrcode_session::ChildForkSeed {
            source_session_id: parent_session_id.clone(),
            source_cursor: parent_model.cursor(),
            first_user_message: parent_model.first_user_message().map(str::to_owned),
            messages: fork_messages,
            activated_deferred_tools: parent_model.model_context.activated_deferred_tools.clone(),
            input_token_anchor,
        });
        (inherited_prompt, seed)
    } else {
        (None, None)
    };

    let task = session_manager
        .spawn_creation_task(async move {
            let result = parent_session
                .spawn_child(astrcode_session::SpawnChildParams {
                    working_dir,
                    model_id,
                    model_override,
                    agent_name: request.name,
                    task: String::new(),
                    extra_system_prompt: request.system_prompt,
                    tool_selection: request.tool_selection,
                    source_extension: request.source_extension,
                    tool_call_id: request.tool_call_id.map(Into::into),
                    initial_system_prompt,
                    fork_seed,
                })
                .await;
            drop(parent_operation);
            result
        })
        .map_err(SessionApiError::internal)?;
    task.await
        .map_err(|error| {
            SessionApiError::internal_msg(format!(
                "child session creation transaction stopped: {error}"
            ))
        })?
        .map_err(SessionApiError::internal)
}

pub(crate) async fn reattach_recycled_child(
    session_manager: &SessionManager,
    parent_sid: &SessionId,
    child_sid: &SessionId,
) -> Result<(), SessionApiError> {
    let events = session_manager
        .replay_events(parent_sid)
        .await
        .map_err(SessionApiError::internal)?;
    let registration = events.iter().rev().find_map(|event| {
        let DurableEventPayload::AgentSessionSpawned {
            child_session_id,
            agent_name,
            task,
            tool_selection,
            tool_call_id,
        } = &event.payload
        else {
            return None;
        };
        (child_session_id == child_sid).then(|| DurableEventPayload::AgentSessionSpawned {
            child_session_id: child_session_id.clone(),
            agent_name: agent_name.clone(),
            task: task.clone(),
            tool_selection: tool_selection.clone(),
            tool_call_id: tool_call_id.clone(),
        })
    });
    let registration = registration.ok_or_else(|| {
        SessionApiError::internal_msg(format!(
            "parent session {parent_sid} has no durable registration for child {child_sid}"
        ))
    })?;

    let parent = session_manager
        .open(parent_sid.clone())
        .await
        .map_err(SessionApiError::internal)?;
    if parent
        .read_model()
        .await
        .map_err(SessionApiError::internal)?
        .agent_sessions
        .iter()
        .any(|link| link.child_session_id == *child_sid)
    {
        return Ok(());
    }

    parent
        .emit_durable(None, registration)
        .await
        .map_err(SessionApiError::internal)?;
    session_manager
        .sync_durable_events_required(parent_sid)
        .await
        .map_err(SessionApiError::internal)
}

pub(crate) async fn record_completed(
    session_manager: &SessionManager,
    parent_sid: &SessionId,
    child_sid: &SessionId,
    summary: &str,
) -> Result<(), TurnScheduleError> {
    record_child_relation(
        session_manager,
        parent_sid,
        ChildRelationUpdate::Completed {
            child_session_id: child_sid.clone(),
            summary: astrcode_core::types::inline_preview(summary, 159),
        },
    )
    .await
}

pub(crate) async fn record_failed(
    session_manager: &SessionManager,
    parent_sid: &SessionId,
    child_sid: &SessionId,
    error: &str,
) -> Result<(), TurnScheduleError> {
    record_child_relation(
        session_manager,
        parent_sid,
        ChildRelationUpdate::Failed {
            child_session_id: child_sid.clone(),
            error: error.to_string(),
        },
    )
    .await
}

pub(crate) async fn record_child_deleted(
    session_manager: &SessionManager,
    parent_sid: &SessionId,
    child_sid: &SessionId,
) -> Result<(), TurnScheduleError> {
    let parent_model = session_manager
        .read_model(parent_sid)
        .await
        .map_err(TurnScheduleError::from)?;
    let still_running = parent_model.agent_sessions.iter().any(|link| {
        link.child_session_id == *child_sid && link.status == AgentSessionStatus::Running
    });
    if !still_running {
        session_manager
            .sync_durable_events_required(parent_sid)
            .await
            .map_err(TurnScheduleError::SessionManager)?;
        return Ok(());
    }
    record_failed(session_manager, parent_sid, child_sid, "deleted").await
}

pub(crate) async fn record_child_recycled(
    session_manager: &SessionManager,
    parent_sid: &SessionId,
    child_sid: &SessionId,
) -> Result<(), TurnScheduleError> {
    record_child_relation(
        session_manager,
        parent_sid,
        ChildRelationUpdate::Recycled {
            child_session_id: child_sid.clone(),
        },
    )
    .await
}

async fn record_child_relation(
    session_manager: &SessionManager,
    parent_sid: &SessionId,
    update: ChildRelationUpdate,
) -> Result<(), TurnScheduleError> {
    let parent_session = session_manager
        .open(parent_sid.clone())
        .await
        .map_err(TurnScheduleError::from)?;
    let parent_model = parent_session
        .read_model()
        .await
        .map_err(TurnScheduleError::Session)?;
    let child_session_id = update.child_session_id();
    let link = parent_model
        .agent_sessions
        .iter()
        .find(|link| &link.child_session_id == child_session_id);
    if update.is_applied(link) {
        session_manager
            .sync_durable_events_required(parent_sid)
            .await
            .map_err(TurnScheduleError::SessionManager)?;
        return Ok(());
    }
    if !update.can_apply(link) {
        return Err(TurnScheduleError::ChildRelationConflict {
            parent_session_id: parent_sid.clone(),
            child_session_id: child_session_id.clone(),
            expected: update.expected().into(),
            actual: link
                .map(|link| format!("{:?}", link.status).to_lowercase())
                .unwrap_or_else(|| "missing".into()),
        });
    }
    let agent_name = link.map(|link| link.agent_name.clone());
    let lifecycle_meta = match &update {
        ChildRelationUpdate::Completed {
            child_session_id, ..
        } => Some((child_session_id.clone(), "completed", None)),
        ChildRelationUpdate::Failed {
            child_session_id,
            error,
        } => Some((child_session_id.clone(), "failed", Some(error.clone()))),
        ChildRelationUpdate::Recycled { .. } => None,
    };
    parent_session
        .emit_durable(None, update.into_payload())
        .await
        .map_err(TurnScheduleError::EventEmit)?;
    session_manager
        .sync_durable_events_required(parent_sid)
        .await
        .map_err(TurnScheduleError::SessionManager)?;
    if let Some((child_session_id, status, child_error)) = lifecycle_meta {
        let mut metadata = serde_json::json!({
            "parentSessionId": parent_sid.as_str(),
            "childSessionId": child_session_id.as_str(),
            "status": status,
        });
        if let Some(obj) = metadata.as_object_mut() {
            if let Some(agent_name) = agent_name {
                obj.insert("agentName".into(), serde_json::Value::String(agent_name));
            }
            if let Some(child_error) = child_error {
                obj.insert("error".into(), serde_json::Value::String(child_error));
            }
        }
        if let Err(error) = parent_session
            .emit_lifecycle_with_metadata(
                astrcode_core::hooks::LifecycleEvent::SubagentCompleted,
                metadata,
            )
            .await
        {
            tracing::warn!(
                parent_session_id = %parent_sid,
                child_session_id = %child_session_id,
                status,
                %error,
                "SubagentCompleted lifecycle hook failed"
            );
        }
    }
    Ok(())
}

pub(crate) fn build_background_agent_notification(
    child_session_id: &SessionId,
    tool_call_id: Option<&str>,
    summary_hint: &str,
    outcome: &ChildTurnOutcome,
) -> String {
    let (status, error, output_body, output_truncated) = match outcome {
        ChildTurnOutcome::Completed { output } => {
            let (body, truncated) = truncate_notification_output(output);
            ("completed", None, body, truncated)
        },
        ChildTurnOutcome::Failed { error } => {
            ("failed", Some(error.as_str()), String::new(), false)
        },
        ChildTurnOutcome::Aborted => ("aborted", Some("aborted"), String::new(), false),
    };
    let summary_hint = (!summary_hint.trim().is_empty()).then_some(summary_hint);
    format_background_agent_notification(
        child_session_id.as_str(),
        tool_call_id,
        status,
        error,
        summary_hint,
        &output_body,
        output_truncated,
    )
}

fn format_background_agent_notification(
    child_session_id: &str,
    tool_call_id: Option<&str>,
    status: &str,
    error: Option<&str>,
    summary_hint: Option<&str>,
    output_body: &str,
    output_truncated: bool,
) -> String {
    let tool_call_line = tool_call_id
        .map(|id| {
            let id = escape_notification_text(id);
            format!("\n<tool-call-id>{id}</tool-call-id>")
        })
        .unwrap_or_default();
    let error_line = error
        .map(|error| {
            let error = escape_notification_text(error);
            format!("\n<error>{error}</error>")
        })
        .unwrap_or_default();
    let output_truncated_line = if output_truncated {
        format!(
            "\n<output-truncated>Showing last {AGENT_NOTIFICATION_OUTPUT_MAX_BYTES} bytes; child \
             session transcript may contain more.</output-truncated>"
        )
    } else {
        String::new()
    };
    let output_section = if output_body.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n<output>{cdata}</output>{output_truncated_line}",
            cdata = wrap_agent_output_cdata(output_body),
        )
    };
    let summary = summary_hint
        .filter(|summary| !summary.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Background agent task {status}"));
    let child_session_id = escape_notification_text(child_session_id);
    let summary = escape_notification_text(&summary);
    format!(
        concat!(
            "<background-agent-notification>",
            "\n<child-session-id>{child_session_id}</child-session-id>{tool_call_line}",
            "\n<status>{status}</status>{error_line}{output_section}",
            "\n<summary>{summary}</summary>",
            "\n</background-agent-notification>",
        ),
        child_session_id = child_session_id,
        tool_call_line = tool_call_line,
        status = status,
        error_line = error_line,
        output_section = output_section,
        summary = summary,
    )
}

fn truncate_notification_output(text: &str) -> (String, bool) {
    if text.len() <= AGENT_NOTIFICATION_OUTPUT_MAX_BYTES {
        return (text.to_owned(), false);
    }
    let mut start = text.len() - AGENT_NOTIFICATION_OUTPUT_MAX_BYTES;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    (text[start..].to_owned(), true)
}

fn wrap_agent_output_cdata(text: &str) -> String {
    if !text.contains("]]>") {
        return format!("<![CDATA[\n{text}\n]]>");
    }
    let escaped = text.replace("]]>", "]]]]><![CDATA[>");
    format!("<![CDATA[\n{escaped}\n]]>")
}

fn escape_notification_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 提取父会话中已完整结算的消息前缀供 `forkContext` 子会话继承。
///
/// 子会话通常在父会话的 `agent` tool call 执行期间被派生，此时父 transcript 尾部包含尚未产生
/// 全部 `ToolResult` 的 `Assistant(ToolCall)` 批次。本函数剥离尾部未闭合的工具调用批次，
/// 避免把悬空 `tool_use` 送给 provider 导致协议拒绝，同时保留此前完整前缀以命中 KV cache。
pub(crate) fn completed_fork_prefix(
    entries: &[astrcode_session_projection::SequencedLlmMessage],
) -> Vec<astrcode_core::llm::TranscriptMessage> {
    use astrcode_core::llm::{LlmContent, LlmRole, TranscriptMessage};

    let mut end = entries.len();
    while end > 0 {
        let mut trailing_tools_start = end;
        let mut resolved_call_ids: HashSet<&str> = HashSet::new();
        while trailing_tools_start > 0
            && entries[trailing_tools_start - 1].message.role == LlmRole::Tool
        {
            trailing_tools_start -= 1;
            for block in &entries[trailing_tools_start].message.content {
                if let LlmContent::ToolResult { tool_call_id, .. } = block {
                    resolved_call_ids.insert(tool_call_id.as_str());
                }
            }
        }

        if trailing_tools_start == 0 {
            end = 0;
            break;
        }

        let prev = &entries[trailing_tools_start - 1].message;
        if prev.role == LlmRole::Assistant {
            let tool_call_ids: Vec<&str> = prev
                .content
                .iter()
                .filter_map(|block| match block {
                    LlmContent::ToolCall { call_id, .. } => Some(call_id.as_str()),
                    _ => None,
                })
                .collect();
            if !tool_call_ids.is_empty() {
                let all_resolved = tool_call_ids
                    .iter()
                    .all(|id| resolved_call_ids.contains(id));
                if !all_resolved {
                    end = trailing_tools_start - 1;
                    continue;
                }
            } else if trailing_tools_start < end {
                end = trailing_tools_start;
                continue;
            }
        } else if trailing_tools_start < end {
            end = trailing_tools_start;
            continue;
        }
        break;
    }

    entries[..end]
        .iter()
        .map(|entry| TranscriptMessage {
            message_id: entry.message_id.clone(),
            message: (*entry.message).clone(),
            origin: entry.origin,
        })
        .collect()
}

/// 谱系遍历错误映射到鉴权 API 错误：环是元数据损坏（internal），parent 解析错误原样透传。
fn parent_chain_walk_api_error(error: ParentChainWalkError<SessionApiError>) -> SessionApiError {
    match error {
        ParentChainWalkError::Cycle(cycle) => SessionApiError::internal_msg(cycle.to_string()),
        ParentChainWalkError::Resolve(error) => error,
    }
}

pub(crate) fn map_turn_schedule_error(error: TurnScheduleError) -> SessionApiError {
    match error {
        TurnScheduleError::TurnAlreadyRunning | TurnScheduleError::QueueFull { .. } => {
            SessionApiError::SessionBusy(error.to_string())
        },
        TurnScheduleError::NoActiveTurn => SessionApiError::NoActiveTurn(error.to_string()),
        TurnScheduleError::EmptyInput | TurnScheduleError::InputTooLarge { .. } => {
            SessionApiError::InvalidInput(error.to_string())
        },
        TurnScheduleError::SessionNotFound(message) => SessionApiError::NotFound(message),
        TurnScheduleError::SessionManager(error) => map_session_storage_error(error),
        error => SessionApiError::internal(error),
    }
}

pub(crate) fn map_session_storage_error(error: SessionManagerError) -> SessionApiError {
    match error {
        error if error.is_not_found() => SessionApiError::NotFound(error.to_string()),
        SessionManagerError::InvalidCursor(message)
        | SessionManagerError::InvalidRequest(message) => SessionApiError::InvalidInput(message),
        SessionManagerError::Storage(astrcode_storage::StorageError::Unsupported(reason)) => {
            SessionApiError::Unsupported(reason)
        },
        error => SessionApiError::internal(error),
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::llm::{LlmContent, LlmMessage, LlmRole};
    use astrcode_session_projection::SequencedLlmMessage;

    use super::*;

    fn shared(message: LlmMessage) -> SequencedLlmMessage {
        SequencedLlmMessage {
            updated_seq: 1,
            message_id: None,
            message: Arc::new(message),
            origin: None,
        }
    }

    #[test]
    fn completed_fork_prefix_strips_in_flight_tool_batch_and_keeps_completed_history() {
        let entries = vec![
            shared(LlmMessage::user("inspect repo")),
            shared(LlmMessage {
                role: LlmRole::Assistant,
                content: vec![LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "read-1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({ "path": "Cargo.toml" }),
                    raw_arguments: None,
                }],
                name: None,
                reasoning_content: None,
            }),
            shared(LlmMessage::tool("read", "read-1", "[workspace]", false)),
            shared(LlmMessage::assistant("ready to delegate")),
            shared(LlmMessage::user("delegate deep check")),
            shared(LlmMessage {
                role: LlmRole::Assistant,
                content: vec![
                    LlmContent::ToolCall {
                        provider_call_id: None,
                        call_id: "agent-1".into(),
                        name: "agent".into(),
                        arguments: serde_json::json!({}),
                        raw_arguments: None,
                    },
                    LlmContent::ToolCall {
                        provider_call_id: None,
                        call_id: "agent-2".into(),
                        name: "agent".into(),
                        arguments: serde_json::json!({}),
                        raw_arguments: None,
                    },
                ],
                name: None,
                reasoning_content: None,
            }),
            // Only agent-1 has settled; agent-2 is still in flight.
            shared(LlmMessage::tool("agent", "agent-1", "done", false)),
        ];

        let prefix = completed_fork_prefix(&entries);
        assert_eq!(prefix.len(), 5);
        assert_eq!(prefix[0].message.role, LlmRole::User);
        assert_eq!(prefix[4].message.role, LlmRole::User);
    }

    #[test]
    fn terminal_payload_keeps_child_identity_and_outcome() {
        let child = SessionId::from("child-session");
        match astrcode_session::payload::agent_session_completed_payload(
            child.clone(),
            "done".into(),
        ) {
            DurableEventPayload::AgentSessionSettled {
                child_session_id,
                outcome: astrcode_core::event::AgentSessionOutcome::Completed { summary },
            } => {
                assert_eq!(child_session_id, child);
                assert_eq!(summary, "done");
            },
            _ => panic!("expected completed child settlement"),
        }
    }

    #[test]
    fn background_agent_notification_includes_structured_output() {
        let message = format_background_agent_notification(
            "child-<1>&",
            Some("call-<9>"),
            "completed",
            None,
            Some("explore <task> & report"),
            "findings here",
            false,
        );
        assert!(message.contains("<child-session-id>child-&lt;1&gt;&amp;</child-session-id>"));
        assert!(message.contains("<tool-call-id>call-&lt;9&gt;</tool-call-id>"));
        assert!(message.contains("<status>completed</status>"));
        assert!(message.contains("findings here"));
        assert!(message.contains("\n<summary>explore &lt;task&gt; &amp; report</summary>"));
    }

    #[test]
    fn truncate_notification_output_respects_utf8_char_boundary() {
        let text = format!("a{}", "中".repeat(AGENT_NOTIFICATION_OUTPUT_MAX_BYTES));
        let (output, truncated) = truncate_notification_output(&text);
        assert!(truncated);
        assert!(output.len() <= AGENT_NOTIFICATION_OUTPUT_MAX_BYTES);
        assert!(!output.contains('\u{FFFD}'));
        assert!(text.ends_with(&output));
    }

    #[test]
    fn map_turn_schedule_error_preserves_structured_api_error_variants() {
        assert!(matches!(
            map_turn_schedule_error(TurnScheduleError::TurnAlreadyRunning),
            SessionApiError::SessionBusy(_)
        ));
        assert!(matches!(
            map_turn_schedule_error(TurnScheduleError::QueueFull { max: 32 }),
            SessionApiError::SessionBusy(_)
        ));
        assert!(matches!(
            map_turn_schedule_error(TurnScheduleError::NoActiveTurn),
            SessionApiError::NoActiveTurn(_)
        ));
        assert!(matches!(
            map_turn_schedule_error(TurnScheduleError::EmptyInput),
            SessionApiError::InvalidInput(_)
        ));
        assert!(matches!(
            map_turn_schedule_error(TurnScheduleError::InputTooLarge { actual: 2, max: 1 }),
            SessionApiError::InvalidInput(_)
        ));
        assert!(matches!(
            map_turn_schedule_error(TurnScheduleError::SessionNotFound("s1".into())),
            SessionApiError::NotFound(_)
        ));
        assert!(matches!(
            map_turn_schedule_error(TurnScheduleError::SessionManager(
                SessionManagerError::InvalidRequest("bad".into())
            )),
            SessionApiError::InvalidInput(_)
        ));
    }
}
