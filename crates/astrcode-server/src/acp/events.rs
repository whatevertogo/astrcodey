//! Event mapping: astrcode `EventPayload` & `SessionReadModel` → ACP `SessionUpdate`.

use std::path::PathBuf;

use agent_client_protocol::v1::schema::{
    AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate, ClientCapabilities,
    CompactionId, CompactionStatus, CompactionUpdate, ContentBlock, ContentChunk,
    CurrentModeUpdate, ImageContent, Notice, NoticeSeverity, Plan, PlanEntry, PlanEntryPriority,
    PlanEntryStatus, SessionInfoUpdate, SessionNotification, SessionUpdate, TextContent, ToolCall,
    ToolCallContent, ToolCallId, ToolCallLocation, ToolCallStatus, ToolCallUpdate,
    ToolCallUpdateFields, ToolKind, UnstructuredCommandInput, UsageUpdate,
};
use astrcode_core::{
    blob::InlineOrBlob,
    event::{
        AssistantDelta, CompactionOutcome, DurableEventPayload, EventPayload, LiveEventPayload,
        ToolCallOutcome, ToolOutputStream, TranscriptRewriteReason,
    },
    llm::LlmContent,
    time::format_rfc3339,
    types::inline_preview,
};
use astrcode_runtime::session_command_contract::SessionCommandEntry;
use astrcode_session_projection::{
    SessionReadModel, TranscriptItem, TranscriptWalkOptions, walk_sequenced_messages,
};

/// ACP schema 的 `ToolCallStatus` 没有 Cancelled；取消以 `Failed` + raw_output
/// 中的此标记表达（生命周期之外的结果语义字段不受影响）。
const ACP_TOOL_CALL_CANCELLED_MARKER: &str = "cancelled";
const MAX_TOOL_CONTENT_PREVIEW_BYTES: usize = 64 * 1024;
const MAX_TITLE_ARG_CHARS: usize = 96;

/// Negotiated client capabilities that gate optional ACP `SessionUpdate` kinds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ClientUpdateCapabilities {
    pub(super) notices: bool,
    pub(super) compaction: bool,
}

impl ClientUpdateCapabilities {
    pub(super) fn from_client_capabilities(caps: &ClientCapabilities) -> Self {
        let session = caps.session.as_ref();
        Self {
            notices: session.is_some_and(|s| s.notices.is_some()),
            compaction: session.is_some_and(|s| s.compaction.is_some()),
        }
    }
}

/// Correlates `CompactionStarted` → `TranscriptRewritten` / `CompactionEnded`
/// under a single stable `CompactionId` so clients patch the entity in place.
#[derive(Debug, Default)]
pub(super) struct CompactionTracker {
    prefix: String,
    counter: u64,
    active_id: Option<CompactionId>,
}

impl CompactionTracker {
    pub(super) fn new(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            counter: 0,
            active_id: None,
        }
    }

    fn begin(&mut self) -> CompactionId {
        self.counter += 1;
        let id = CompactionId::new(format!("compact-{}-{}", self.prefix, self.counter));
        self.active_id = Some(id.clone());
        id
    }

    fn finish_or_new(&mut self, fallback_suffix: u64) -> CompactionId {
        self.active_id.take().unwrap_or_else(|| {
            CompactionId::new(format!("compact-{}-{fallback_suffix}", self.prefix))
        })
    }

    fn take_active(&mut self) -> Option<CompactionId> {
        self.active_id.take()
    }
}

/// Convert an astrcode `EventPayload` into zero or more ACP `SessionNotification`s
/// for the given session.
pub(super) fn to_session_notifications(
    session_id: &str,
    payload: &EventPayload,
    client_caps: ClientUpdateCapabilities,
    compaction: &mut CompactionTracker,
) -> Vec<SessionNotification> {
    to_session_updates(payload, client_caps, compaction)
        .into_iter()
        .map(|update| SessionNotification::new(session_id.to_string(), update))
        .collect()
}

pub(super) fn text_chunk(delta: String) -> SessionUpdate {
    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
        delta,
    ))))
}

fn user_text_chunk(delta: String) -> SessionUpdate {
    SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
        delta,
    ))))
}

fn thought_chunk(delta: String) -> SessionUpdate {
    SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
        delta,
    ))))
}

pub(super) fn available_commands_notification(
    session_id: &str,
    commands: &[SessionCommandEntry],
) -> SessionNotification {
    let available = commands
        .iter()
        .map(|cmd| {
            let mut item = AvailableCommand::new(cmd.name.clone(), cmd.description.clone());
            if cmd.args_schema.is_some() || cmd.argument_completions {
                item = item.input(AvailableCommandInput::Unstructured(
                    UnstructuredCommandInput::new(format!("Arguments for /{}", cmd.name)),
                ));
            }
            item
        })
        .collect();
    SessionNotification::new(
        session_id.to_string(),
        SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(available)),
    )
}

pub(super) fn session_info_notification(
    session_id: &str,
    title: Option<String>,
    updated_at: Option<String>,
) -> Option<SessionNotification> {
    if title.is_none() && updated_at.is_none() {
        return None;
    }
    let mut update = SessionInfoUpdate::new();
    if let Some(title) = title {
        update = update.title(title);
    }
    if let Some(updated_at) = updated_at {
        update = update.updated_at(updated_at);
    }
    Some(SessionNotification::new(
        session_id.to_string(),
        SessionUpdate::SessionInfoUpdate(update),
    ))
}

/// Replay a persisted [`SessionReadModel`] into ordered ACP `SessionNotification`s
/// for `session/load`.
pub(super) fn replay_read_model_notifications(
    session_id: &str,
    read_model: &SessionReadModel,
) -> Vec<SessionNotification> {
    let mut updates = Vec::new();

    walk_sequenced_messages(
        &read_model.model_context.messages,
        TranscriptWalkOptions::default(),
        |item| match item {
            TranscriptItem::User { message, .. } => {
                for block in &message.content {
                    match block {
                        LlmContent::Text { text } if !text.is_empty() => {
                            updates.push(user_text_chunk(text.clone()));
                        },
                        LlmContent::Image {
                            source: InlineOrBlob::Inline(data),
                            media_type,
                            ..
                        } => {
                            updates.push(SessionUpdate::UserMessageChunk(ContentChunk::new(
                                ContentBlock::Image(ImageContent::new(
                                    data.clone(),
                                    media_type.clone(),
                                )),
                            )));
                        },
                        LlmContent::Image { filename, .. } => {
                            let label = filename.as_deref().unwrap_or("image");
                            updates.push(user_text_chunk(format!("[image: {label}]")));
                        },
                        LlmContent::Attachment { filename, .. } => {
                            let label = filename.as_deref().unwrap_or("attachment");
                            updates.push(user_text_chunk(format!("[attachment: {label}]")));
                        },
                        _ => {},
                    }
                }
            },
            TranscriptItem::AssistantMessage { message, .. } => {
                if let Some(reasoning) = &message.reasoning_content
                    && !reasoning.is_empty()
                {
                    updates.push(thought_chunk(reasoning.clone()));
                }
                for block in &message.content {
                    match block {
                        LlmContent::Thinking { thinking, .. } if !thinking.is_empty() => {
                            updates.push(thought_chunk(thinking.clone()));
                        },
                        LlmContent::Text { text } if !text.is_empty() => {
                            updates.push(text_chunk(text.clone()));
                        },
                        _ => {},
                    }
                }
            },
            TranscriptItem::ToolCall {
                call_id,
                name,
                arguments,
                ..
            } => {
                let locations = extract_tool_locations(arguments);
                let mut call =
                    ToolCall::new(ToolCallId::new(call_id), format_tool_title(name, arguments))
                        .kind(infer_tool_kind(name))
                        .status(ToolCallStatus::Pending)
                        .raw_input(arguments.clone());
                if !locations.is_empty() {
                    call = call.locations(locations);
                }
                updates.push(SessionUpdate::ToolCall(call));
            },
            TranscriptItem::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } => {
                let status = if is_error {
                    ToolCallStatus::Failed
                } else {
                    ToolCallStatus::Completed
                };
                let fields = settled_tool_fields(
                    status,
                    content,
                    serde_json::json!({
                        "content": content,
                        "is_error": is_error,
                    }),
                );
                updates.push(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    ToolCallId::new(tool_call_id),
                    fields,
                )));
            },
            TranscriptItem::CompactSummary { .. }
            | TranscriptItem::System { .. }
            | TranscriptItem::UnstructuredTool { .. } => {},
        },
    );

    if let Some(anchor) = &read_model.model_context.usage
        && anchor.model_context_window > 0
    {
        updates.push(SessionUpdate::UsageUpdate(UsageUpdate::new(
            anchor.context_tokens as u64,
            anchor.model_context_window as u64,
        )));
    }

    let mut notifications: Vec<SessionNotification> = updates
        .into_iter()
        .map(|update| SessionNotification::new(session_id.to_string(), update))
        .collect();

    if let Some(info) = session_info_notification(
        session_id,
        read_model.first_user_message().map(str::to_owned),
        Some(format_rfc3339(read_model.stats.updated_at)),
    ) {
        notifications.push(info);
    }

    notifications
}

fn to_session_updates(
    payload: &EventPayload,
    client_caps: ClientUpdateCapabilities,
    compaction: &mut CompactionTracker,
) -> Vec<SessionUpdate> {
    match payload {
        EventPayload::Durable(payload) => durable_session_updates(payload, client_caps, compaction),
        EventPayload::Live(payload) => live_session_updates(payload, client_caps, compaction),
    }
}

fn durable_session_updates(
    payload: &DurableEventPayload,
    client_caps: ClientUpdateCapabilities,
    compaction: &mut CompactionTracker,
) -> Vec<SessionUpdate> {
    match payload {
        DurableEventPayload::ToolCallRequested {
            call_id,
            tool_name,
            arguments,
            ..
        } => {
            let parsed_args = astrcode_core::tool::parse_tool_arguments(arguments)
                .unwrap_or_else(|_| serde_json::Value::String(arguments.clone()));
            let title = format_tool_title(tool_name, &parsed_args);
            let fields = pending_tool_call_fields(tool_name, title, &parsed_args);
            vec![SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                ToolCallId::new(call_id.as_str()),
                fields,
            ))]
        },

        DurableEventPayload::ToolCallSettled {
            call_id,
            result,
            outcome,
            ..
        } => {
            let status = if *outcome == ToolCallOutcome::Completed {
                ToolCallStatus::Completed
            } else {
                ToolCallStatus::Failed
            };
            let fields = settled_tool_fields(
                status,
                &result.content,
                serde_json::json!({
                    "content": result.content,
                    "is_error": result.is_error,
                    "error": result.error,
                    "metadata": result.metadata,
                    "duration_ms": result.duration_ms,
                    ACP_TOOL_CALL_CANCELLED_MARKER: *outcome == ToolCallOutcome::Cancelled,
                }),
            );
            let mut updates = vec![SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                ToolCallId::new(call_id.as_str()),
                fields,
            ))];

            if *outcome == ToolCallOutcome::Completed && !result.is_error {
                if let Some(plan) = extract_plan_from_metadata(&result.metadata) {
                    updates.push(SessionUpdate::Plan(plan));
                }
                if let Some(mode_id) = extract_switched_mode(&result.metadata) {
                    updates.push(SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(
                        mode_id,
                    )));
                }
            }
            updates
        },

        DurableEventPayload::TokenUsageRecorded {
            usage,
            model_context_window,
        } => {
            if *model_context_window > 0
                && let Some(used) = usage.context_tokens_after_response()
            {
                vec![SessionUpdate::UsageUpdate(UsageUpdate::new(
                    used,
                    *model_context_window as u64,
                ))]
            } else {
                Vec::new()
            }
        },

        DurableEventPayload::TranscriptRewritten {
            source_seq,
            reason: TranscriptRewriteReason::Compaction(details),
            ..
        } => {
            if !client_caps.compaction {
                return Vec::new();
            }
            let id = compaction.finish_or_new(*source_seq);
            let mut update = CompactionUpdate::new(id, CompactionStatus::Completed);
            if !details.summary.is_empty() {
                update = update.summary(vec![ContentBlock::Text(TextContent::new(
                    details.summary.clone(),
                ))]);
            }
            vec![SessionUpdate::CompactionUpdate(update)]
        },

        DurableEventPayload::RecapGenerated { text, .. } => {
            if client_caps.notices && !text.is_empty() {
                vec![SessionUpdate::Notice(
                    Notice::new(NoticeSeverity::Info, "Session recap").description(text.clone()),
                )]
            } else {
                Vec::new()
            }
        },

        DurableEventPayload::ErrorOccurred {
            message,
            recoverable,
            ..
        } => vec![error_session_update(message, *recoverable, client_caps)],

        _ => Vec::new(),
    }
}

fn live_session_updates(
    payload: &LiveEventPayload,
    client_caps: ClientUpdateCapabilities,
    compaction: &mut CompactionTracker,
) -> Vec<SessionUpdate> {
    match payload {
        LiveEventPayload::AssistantMessageDelta {
            delta: AssistantDelta::Text(delta),
            ..
        } => vec![text_chunk(delta.clone())],

        LiveEventPayload::AssistantMessageDelta {
            delta: AssistantDelta::Reasoning(delta),
            ..
        } => vec![thought_chunk(delta.clone())],

        LiveEventPayload::ToolCallPreviewStarted {
            call_id, tool_name, ..
        } => vec![SessionUpdate::ToolCall(
            ToolCall::new(ToolCallId::new(call_id.as_str()), tool_name.clone())
                .kind(infer_tool_kind(tool_name))
                .status(ToolCallStatus::Pending),
        )],

        LiveEventPayload::ToolExecutionStarted { call_id, tool_name } => {
            vec![SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                ToolCallId::new(call_id.as_str()),
                ToolCallUpdateFields::new()
                    .kind(Some(infer_tool_kind(tool_name)))
                    .status(Some(ToolCallStatus::InProgress)),
            ))]
        },

        LiveEventPayload::ToolCallPreviewDiscarded { call_id } => {
            vec![SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                ToolCallId::new(call_id.as_str()),
                completed_tool_fields(
                    ToolCallStatus::Failed,
                    serde_json::json!({"previewDiscarded": true}),
                ),
            ))]
        },

        LiveEventPayload::ToolOutputDelta {
            call_id,
            stream,
            delta,
        } => vec![SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            ToolCallId::new(call_id.as_str()),
            ToolCallUpdateFields::new()
                .status(Some(ToolCallStatus::InProgress))
                .content(Some(vec![ToolCallContent::from(format!(
                    "{}: {delta}",
                    stream_name(*stream)
                ))]))
                .raw_output(Some(serde_json::json!({
                    "stream": stream_name(*stream),
                    "delta": delta,
                }))),
        ))],

        LiveEventPayload::CompactionStarted => {
            if !client_caps.compaction {
                return Vec::new();
            }
            let id = compaction.begin();
            vec![SessionUpdate::CompactionUpdate(CompactionUpdate::new(
                id,
                CompactionStatus::InProgress,
            ))]
        },

        LiveEventPayload::CompactionEnded { outcome } => {
            if !client_caps.compaction {
                return Vec::new();
            }
            match outcome {
                CompactionOutcome::Completed { .. } => {
                    // Usually already completed by `TranscriptRewritten`; emit only if still
                    // active.
                    compaction
                        .take_active()
                        .map(|id| {
                            SessionUpdate::CompactionUpdate(CompactionUpdate::new(
                                id,
                                CompactionStatus::Completed,
                            ))
                        })
                        .into_iter()
                        .collect()
                },
                CompactionOutcome::Failed { reason } => {
                    let id = compaction.finish_or_new(0);
                    vec![SessionUpdate::CompactionUpdate(
                        CompactionUpdate::new(id, CompactionStatus::Failed).error(reason.clone()),
                    )]
                },
                CompactionOutcome::Skipped { reason } => {
                    let id = compaction.finish_or_new(0);
                    vec![SessionUpdate::CompactionUpdate(
                        CompactionUpdate::new(id, CompactionStatus::Cancelled)
                            .error(reason.clone()),
                    )]
                },
            }
        },

        LiveEventPayload::LlmRetrying {
            status,
            attempt,
            max_retries,
            delay_ms,
        } => {
            if !client_caps.notices {
                return Vec::new();
            }
            let detail = match status {
                Some(code) => format!("HTTP {code}; retrying in {delay_ms}ms"),
                None => format!("Transient transport error; retrying in {delay_ms}ms"),
            };
            vec![SessionUpdate::Notice(
                Notice::new(
                    NoticeSeverity::Warning,
                    format!("Retrying LLM request ({attempt}/{max_retries})"),
                )
                .description(detail),
            )]
        },

        LiveEventPayload::LlmRetryRecovered => {
            if !client_caps.notices {
                return Vec::new();
            }
            vec![SessionUpdate::Notice(Notice::new(
                NoticeSeverity::Info,
                "LLM connection recovered",
            ))]
        },

        LiveEventPayload::ErrorOccurred {
            message,
            recoverable,
            ..
        } => vec![error_session_update(message, *recoverable, client_caps)],

        // Events that don't have a direct ACP equivalent are silently ignored.
        _ => Vec::new(),
    }
}

fn error_session_update(
    message: &str,
    recoverable: bool,
    client_caps: ClientUpdateCapabilities,
) -> SessionUpdate {
    if client_caps.notices {
        let severity = if recoverable {
            NoticeSeverity::Warning
        } else {
            NoticeSeverity::Error
        };
        let title = if message.trim().is_empty() {
            "Session error".to_string()
        } else {
            message.to_string()
        };
        SessionUpdate::Notice(Notice::new(severity, title))
    } else {
        text_chunk(format!("[Error] {message}"))
    }
}

pub(super) fn pending_tool_call_fields(
    tool_name: &str,
    title: String,
    args: &serde_json::Value,
) -> ToolCallUpdateFields {
    let locations = extract_tool_locations(args);
    let mut fields = ToolCallUpdateFields::new()
        .title(Some(title))
        .kind(Some(infer_tool_kind(tool_name)))
        .status(Some(ToolCallStatus::Pending))
        .raw_input(Some(args.clone()));
    if !locations.is_empty() {
        fields = fields.locations(Some(locations));
    }
    fields
}

fn tool_name_tokens(tool_name: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut prev_lower = false;
    for ch in tool_name.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            prev_lower = false;
            continue;
        }
        if ch.is_ascii_uppercase() && prev_lower && !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
        current.push(ch.to_ascii_lowercase());
        prev_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn infer_tool_kind(tool_name: &str) -> ToolKind {
    let lower = tool_name.to_ascii_lowercase();
    match lower.as_str() {
        "switchmode" | "switch_mode" => return ToolKind::SwitchMode,
        "todowrite" | "todo_write" | "upsertsessionplan" | "upsert_session_plan" => {
            return ToolKind::Think;
        },
        "list_dir" | "ls" => return ToolKind::Read,
        _ => {},
    }

    let tokens = tool_name_tokens(tool_name);
    let has = |candidates: &[&str]| {
        tokens
            .iter()
            .any(|token| candidates.iter().any(|candidate| token == candidate))
    };

    if has(&["read"]) {
        ToolKind::Read
    } else if has(&["delete", "remove", "rm"]) {
        ToolKind::Delete
    } else if has(&["move", "rename", "mv"]) {
        ToolKind::Move
    } else if has(&["edit", "write", "patch", "replace"]) {
        ToolKind::Edit
    } else if has(&["grep", "glob", "search", "find"]) || tokens.first().is_some_and(|t| t == "lsp")
    {
        ToolKind::Search
    } else if has(&["shell", "bash", "exec", "execute", "process", "command"]) {
        ToolKind::Execute
    } else if has(&["fetch", "http", "url"]) || tokens.first().is_some_and(|t| t == "web") {
        ToolKind::Fetch
    } else {
        ToolKind::Other
    }
}

pub(super) fn format_tool_title(tool_name: &str, args: &serde_json::Value) -> String {
    const PRIMARY_KEYS: [&str; 6] = [
        "description",
        "command",
        "file_path",
        "path",
        "pattern",
        "url",
    ];
    for key in PRIMARY_KEYS {
        if let Some(value) = args
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return format!(
                "{tool_name}: {}",
                inline_preview(value, MAX_TITLE_ARG_CHARS)
            );
        }
    }
    tool_name.to_string()
}

fn extract_tool_locations(args: &serde_json::Value) -> Vec<ToolCallLocation> {
    let path = args
        .get("file_path")
        .or_else(|| args.get("path"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(path) = path else {
        return Vec::new();
    };
    let line = args
        .get("line")
        .or_else(|| args.get("start_line"))
        .or_else(|| args.get("offset"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0);
    vec![ToolCallLocation::new(PathBuf::from(path)).line(line)]
}

fn extract_plan_from_metadata(
    metadata: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Option<Plan> {
    let items = metadata.get("newTodos")?.as_array()?;
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let content = item
            .get("content")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())?;
        let status = match item
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("pending")
        {
            "in_progress" => PlanEntryStatus::InProgress,
            "completed" => PlanEntryStatus::Completed,
            _ => PlanEntryStatus::Pending,
        };
        let priority = match item
            .get("priority")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("medium")
        {
            "high" => PlanEntryPriority::High,
            "low" => PlanEntryPriority::Low,
            _ => PlanEntryPriority::Medium,
        };
        entries.push(PlanEntry::new(content.to_string(), priority, status));
    }
    Some(Plan::new(entries))
}

fn extract_switched_mode(
    metadata: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Option<String> {
    metadata
        .get("toMode")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn truncate_tool_content(content: &str) -> String {
    if content.len() <= MAX_TOOL_CONTENT_PREVIEW_BYTES {
        return content.to_string();
    }
    let prefix = astrcode_core::types::utf8_prefix(content, MAX_TOOL_CONTENT_PREVIEW_BYTES);
    format!("{prefix}\n...[truncated; see rawOutput for full result]")
}

fn settled_tool_fields(
    status: ToolCallStatus,
    content: &str,
    raw_output: serde_json::Value,
) -> ToolCallUpdateFields {
    let mut fields = completed_tool_fields(status, raw_output);
    if !content.is_empty() {
        fields = fields.content(Some(vec![ToolCallContent::from(truncate_tool_content(
            content,
        ))]));
    }
    fields
}

fn completed_tool_fields(
    status: ToolCallStatus,
    raw_output: serde_json::Value,
) -> ToolCallUpdateFields {
    ToolCallUpdateFields::new()
        .status(Some(status))
        .raw_output(Some(raw_output))
}

fn stream_name(stream: ToolOutputStream) -> &'static str {
    match stream {
        ToolOutputStream::Stdout => "stdout",
        ToolOutputStream::Stderr => "stderr",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use astrcode_core::{
        compaction::CompactStrategy,
        event::{
            CompactionDetails, CompactionOutcome, EventPayload, ToolOutputStream,
            TranscriptRewriteReason,
        },
        llm::LlmTokenUsage,
        tool::ToolResult,
        types::ToolCallId as CoreToolCallId,
    };

    use super::*;

    fn single_update(
        payload: &EventPayload,
        caps: ClientUpdateCapabilities,
    ) -> Option<SessionUpdate> {
        let mut tracker = CompactionTracker::new("turn-1");
        to_session_updates(payload, caps, &mut tracker)
            .into_iter()
            .next()
    }

    #[test]
    fn maps_tool_output_delta_to_tool_update() {
        let update = single_update(
            &EventPayload::Live(LiveEventPayload::ToolOutputDelta {
                call_id: CoreToolCallId::from("call-1"),
                stream: ToolOutputStream::Stdout,
                delta: "hello".into(),
            }),
            ClientUpdateCapabilities::default(),
        )
        .unwrap();

        let SessionUpdate::ToolCallUpdate(update) = update else {
            panic!("expected tool call update");
        };

        assert_eq!(update.tool_call_id, ToolCallId::new("call-1"));
        assert_eq!(update.fields.status, Some(ToolCallStatus::InProgress));
        assert!(update.fields.raw_output.is_some());
    }

    #[test]
    fn maps_tool_requested_with_kind_title_and_location() {
        let update = single_update(
            &EventPayload::Durable(DurableEventPayload::ToolCallRequested {
                call_id: "call-read".into(),
                provider_call_id: "p1".into(),
                tool_name: "read_file".into(),
                arguments: r#"{"file_path":"/workspace/src/main.rs","offset":42}"#.into(),
            }),
            ClientUpdateCapabilities::default(),
        )
        .unwrap();

        let SessionUpdate::ToolCallUpdate(update) = update else {
            panic!("expected tool call update");
        };
        assert_eq!(update.fields.kind, Some(ToolKind::Read));
        assert_eq!(
            update.fields.title.as_deref(),
            Some("read_file: /workspace/src/main.rs")
        );
        let locations = update.fields.locations.expect("locations should be set");
        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].path, PathBuf::from("/workspace/src/main.rs"));
        assert_eq!(locations[0].line, Some(42));
    }

    #[test]
    fn maps_tool_terminal_events_to_lifecycle_statuses() {
        let cases = [
            (
                DurableEventPayload::ToolCallSettled {
                    call_id: "call-ok".into(),
                    result: ToolResult::success("done"),
                    outcome: astrcode_core::event::ToolCallOutcome::Completed,
                },
                ToolCallStatus::Completed,
                false,
            ),
            // `is_error` 是结果语义，不影响生命周期状态。
            (
                DurableEventPayload::ToolCallSettled {
                    call_id: "call-domain-error".into(),
                    result: ToolResult::error("domain error"),
                    outcome: astrcode_core::event::ToolCallOutcome::Completed,
                },
                ToolCallStatus::Completed,
                false,
            ),
            (
                DurableEventPayload::ToolCallSettled {
                    call_id: "call-failed".into(),
                    outcome: astrcode_core::event::ToolCallOutcome::Failed,
                    result: astrcode_core::tool::ToolResult::error("executor failed")
                        .with_metadata(BTreeMap::new())
                        .with_duration_ms(Some(7)),
                },
                ToolCallStatus::Failed,
                false,
            ),
            // ACP schema 无 Cancelled：取消以 Failed + raw_output 标记表达。
            (
                DurableEventPayload::ToolCallSettled {
                    call_id: "call-cancelled".into(),
                    outcome: astrcode_core::event::ToolCallOutcome::Cancelled,
                    result: astrcode_core::tool::ToolResult::error(format!(
                        "Tool cancelled: {}",
                        "turn aborted".to_owned()
                    ))
                    .with_duration_ms(Some(8)),
                },
                ToolCallStatus::Failed,
                true,
            ),
        ];

        for (payload, expected_status, expected_cancelled_marker) in cases {
            let update = single_update(
                &EventPayload::Durable(payload),
                ClientUpdateCapabilities::default(),
            )
            .unwrap();
            let SessionUpdate::ToolCallUpdate(update) = update else {
                panic!("expected tool call update");
            };
            assert_eq!(update.fields.status, Some(expected_status));
            assert!(update.fields.content.is_some());
            assert_eq!(
                update
                    .fields
                    .raw_output
                    .as_ref()
                    .and_then(|value| value[ACP_TOOL_CALL_CANCELLED_MARKER].as_bool())
                    .unwrap_or(false),
                expected_cancelled_marker,
            );
        }
    }

    #[test]
    fn maps_todo_write_and_switch_mode_settlements_to_plan_and_mode_updates() {
        let mut todo_meta = BTreeMap::new();
        todo_meta.insert(
            "newTodos".into(),
            serde_json::json!([
                {"content": "Inspect code", "status": "completed"},
                {"content": "Write tests", "status": "in_progress"}
            ]),
        );
        let mut tracker = CompactionTracker::new("turn-1");
        let updates = to_session_updates(
            &EventPayload::Durable(DurableEventPayload::ToolCallSettled {
                call_id: "call-todo".into(),
                outcome: ToolCallOutcome::Completed,
                result: ToolResult::text("ok".to_string(), false, todo_meta),
            }),
            ClientUpdateCapabilities::default(),
            &mut tracker,
        );
        assert_eq!(updates.len(), 2);
        let SessionUpdate::Plan(plan) = &updates[1] else {
            panic!("expected Plan update after todo write");
        };
        assert_eq!(plan.entries.len(), 2);
        assert_eq!(plan.entries[0].status, PlanEntryStatus::Completed);
        assert_eq!(plan.entries[1].status, PlanEntryStatus::InProgress);

        let mut mode_meta = BTreeMap::new();
        mode_meta.insert("toMode".into(), serde_json::json!("plan"));
        let mode_updates = to_session_updates(
            &EventPayload::Durable(DurableEventPayload::ToolCallSettled {
                call_id: "call-mode".into(),
                outcome: ToolCallOutcome::Completed,
                result: ToolResult::text("Switched to plan".to_string(), false, mode_meta),
            }),
            ClientUpdateCapabilities::default(),
            &mut tracker,
        );
        assert_eq!(mode_updates.len(), 2);
        let SessionUpdate::CurrentModeUpdate(mode_update) = &mode_updates[1] else {
            panic!("expected CurrentModeUpdate after switchMode");
        };
        assert_eq!(mode_update.current_mode_id.0.as_ref(), "plan");
    }

    #[test]
    fn maps_token_usage_to_usage_update() {
        let update = single_update(
            &EventPayload::Durable(DurableEventPayload::TokenUsageRecorded {
                usage: LlmTokenUsage {
                    input_tokens: Some(1200),
                    output_tokens: Some(300),
                    total_tokens: Some(1500),
                    ..Default::default()
                },
                model_context_window: 128_000,
            }),
            ClientUpdateCapabilities::default(),
        )
        .unwrap();

        let SessionUpdate::UsageUpdate(usage) = update else {
            panic!("expected UsageUpdate");
        };
        assert_eq!(usage.used, 1500);
        assert_eq!(usage.size, 128_000);
    }

    #[test]
    fn gates_notices_and_compaction_updates_on_client_capabilities() {
        let retry_event = EventPayload::Live(LiveEventPayload::LlmRetrying {
            status: Some(429),
            attempt: 1,
            max_retries: 3,
            delay_ms: 500,
        });
        assert!(single_update(&retry_event, ClientUpdateCapabilities::default()).is_none());
        let with_notices = ClientUpdateCapabilities {
            notices: true,
            compaction: false,
        };
        let SessionUpdate::Notice(notice) = single_update(&retry_event, with_notices).unwrap()
        else {
            panic!("expected Notice when client advertises session.notices");
        };
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert!(notice.title.contains("1/3"));

        let err_event = EventPayload::Live(LiveEventPayload::ErrorOccurred {
            code: 500,
            message: "boom".into(),
            recoverable: false,
        });
        assert!(matches!(
            single_update(&err_event, ClientUpdateCapabilities::default()),
            Some(SessionUpdate::AgentMessageChunk(_))
        ));
        assert!(matches!(
            single_update(&err_event, with_notices),
            Some(SessionUpdate::Notice(_))
        ));

        let with_compaction = ClientUpdateCapabilities {
            notices: false,
            compaction: true,
        };
        let mut tracker = CompactionTracker::new("turn-9");
        let started = to_session_updates(
            &EventPayload::Live(LiveEventPayload::CompactionStarted),
            with_compaction,
            &mut tracker,
        );
        let SessionUpdate::CompactionUpdate(started_update) = &started[0] else {
            panic!("expected CompactionUpdate");
        };
        assert_eq!(started_update.status, CompactionStatus::InProgress);

        let completed = to_session_updates(
            &EventPayload::Durable(DurableEventPayload::TranscriptRewritten {
                source_seq: 12,
                source_fingerprint: "fp".into(),
                messages: Vec::new(),
                reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                    trigger: "auto".into(),
                    pre_tokens: 1000,
                    post_tokens: 200,
                    summary: "compacted summary".into(),
                    transcript_path: None,
                    strategy: CompactStrategy::Auto,
                }),
            }),
            with_compaction,
            &mut tracker,
        );
        let SessionUpdate::CompactionUpdate(done_update) = &completed[0] else {
            panic!("expected completed CompactionUpdate");
        };
        assert_eq!(done_update.compaction_id, started_update.compaction_id);
        assert_eq!(done_update.status, CompactionStatus::Completed);

        // CompactionEnded::Completed after TranscriptRewritten is a no-op (no duplicate update)
        let ended = to_session_updates(
            &EventPayload::Live(LiveEventPayload::CompactionEnded {
                outcome: CompactionOutcome::Completed {
                    messages_removed: 4,
                },
            }),
            with_compaction,
            &mut tracker,
        );
        assert!(ended.is_empty());
    }
}
