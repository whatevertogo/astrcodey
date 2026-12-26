//! Pure runtime notification reducer: maps `RuntimeStreamEvent` onto `AppState`.

use astrcode_core::{
    event::{
        AgentSessionOutcome, AssistantDelta, CompactionOutcome, DurableEventPayload, Event,
        EventPayload, LiveEventPayload, ToolCallOutcome, TurnEndReason,
    },
    llm::LlmContent,
    tool::parse_tool_arguments,
    types::inline_preview,
};
use astrcode_runtime::{RuntimeNotification, session_command_contract::InteractiveCommandSurface};
use astrcode_session_projection::{
    SessionReadModel, SessionSummary, TranscriptItem, TranscriptWalkOptions,
    walk_sequenced_messages,
};
use serde_json::Value;

use crate::{
    transport::RuntimeStreamEvent,
    tui::{
        commands::{RegisteredKeybinding, SlashCommandSpec},
        state::{AppState, ApprovalModal, SessionEntry},
        transcript::{
            ChildAgentStep, NoticeTone, ToolStatus, extract_diff_data, first_line_preview,
            summarize_tool_call, summarize_tool_result,
        },
    },
};

/// Applies one runtime stream event to `AppState`.
pub(crate) fn apply_runtime_event(state: &mut AppState, event: &RuntimeStreamEvent) {
    match event {
        RuntimeStreamEvent::BootstrapError(message) => {
            state.show_error(message.clone());
        },
        RuntimeStreamEvent::Notification(notification) => match notification.as_ref() {
            RuntimeNotification::Event(event) => apply_session_event(state, event),
            RuntimeNotification::SessionResumed {
                session_id,
                state: read_model,
            } => {
                apply_session_resumed(state, session_id.as_str(), read_model);
            },
            RuntimeNotification::ExtensionCommandResult {
                command_name,
                content,
                is_error,
            } => {
                let tone = if *is_error {
                    NoticeTone::Error
                } else {
                    NoticeTone::Info
                };
                let title = if *is_error {
                    format!("{command_name} (error)")
                } else {
                    command_name.clone()
                };
                state.transcript.push_notice(title, content.clone(), tone);
            },
            RuntimeNotification::ExtensionRegistryChanged => {
                state.extension_commands.clear();
                state.extension_command_names.clear();
                state.keybindings.clear();
                state.needs_extension_refresh = true;
                state.status_text = "Reloading commands…".to_string();
            },
            RuntimeNotification::SessionDeleted { session_id } => {
                state
                    .available_sessions
                    .retain(|entry| entry.session_id != session_id.as_str());
                if state.active_session_id.as_deref() == Some(session_id.as_str()) {
                    state.active_session_id = None;
                    state.is_streaming = false;
                    state.status_text = "Session deleted".to_string();
                    state.transcript.push_notice(
                        "Session Deleted".to_string(),
                        "Current session was deleted.".to_string(),
                        NoticeTone::Info,
                    );
                }
            },
            RuntimeNotification::SessionCreated { .. }
            | RuntimeNotification::SessionUpdated { .. }
            | RuntimeNotification::ConfigChanged => {},
        },
    }
}

/// Applies the runtime's interactive command surface (host + extension commands & keybindings).
pub(crate) fn apply_command_surface(state: &mut AppState, surface: InteractiveCommandSurface) {
    state.extension_commands = surface
        .commands
        .into_iter()
        .map(|info| SlashCommandSpec {
            name: info.name,
            description: info.description,
            needs_argument: info.needs_argument,
            category: "Runtime",
        })
        .collect();
    state.extension_command_names = state
        .extension_commands
        .iter()
        .map(|cmd| cmd.name.clone())
        .collect();
    state.keybindings = surface
        .keybindings
        .into_iter()
        .map(|kb| RegisteredKeybinding {
            key: kb.key,
            command: kb.command,
            arguments: kb.arguments,
        })
        .collect();
    if state.status_text == "Starting runtime…" || state.status_text == "Reloading commands…" {
        state.status_text = "Ready".to_string();
    }
}

/// Updates the cached session list for `/resume`.
pub(crate) fn apply_session_list(state: &mut AppState, sessions: &[SessionSummary]) {
    state.available_sessions = sessions
        .iter()
        .map(|s| {
            let sid = s.session_id.as_str();
            let title = s
                .first_user_message
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .map(|t| inline_preview(t, 64))
                .unwrap_or_else(|| short_id(sid).to_string());
            SessionEntry {
                session_id: sid.to_string(),
                title,
                working_dir: s.working_dir.clone(),
                is_child: s.parent_session_id.is_some(),
                last_active_at: (!s.updated_at.is_empty()).then(|| s.updated_at.clone()),
            }
        })
        .collect();
}

fn apply_session_event(state: &mut AppState, event: &Event) {
    // Root vs child session routing invariant:
    // Child sessions (`parent.is_some()`) MUST NEVER hijack `active_session_id`.
    if let EventPayload::Durable(DurableEventPayload::SessionStarted(started)) = &event.payload {
        if started.parent.is_some() {
            if let Some(call_id) = state
                .child_session_map
                .get(event.session_id.as_str())
                .cloned()
            {
                apply_child_session_event(state, &call_id, event);
            }
            return;
        }
    } else if let Some(active) = &state.active_session_id
        && event.session_id.as_str() != active.as_str()
    {
        if let Some(call_id) = state
            .child_session_map
            .get(event.session_id.as_str())
            .cloned()
        {
            apply_child_session_event(state, &call_id, event);
        }
        return;
    }

    match &event.payload {
        EventPayload::Durable(DurableEventPayload::SessionStarted(started)) => {
            state.active_session_id = Some(event.session_id.to_string());
            state.set_working_dir(started.working_dir.clone());
            state.model_name = started.model_id.clone();
            state.context_used_tokens = 0;
            state.context_window_tokens = 0;
            state.tool_names.clear();
            state.child_session_map.clear();
            state.status_text = "Ready".to_string();
            state.show_toast(
                format!("Session {}", short_id(event.session_id.as_str())),
                NoticeTone::Info,
            );
        },
        EventPayload::Durable(DurableEventPayload::TurnStarted) => {
            state.is_streaming = true;
            state.status_text = "Working".to_string();
        },
        EventPayload::Durable(DurableEventPayload::TurnEnded { reason }) => {
            state.is_streaming = false;
            state.status_text = ready_status(reason);
        },
        EventPayload::Live(LiveEventPayload::AgentRunStarted) => {
            state.is_streaming = true;
            state.status_text = "Agent running".to_string();
        },
        EventPayload::Live(LiveEventPayload::AgentRunEnded { reason }) => {
            state.is_streaming = false;
            state.status_text = ready_status(reason);
        },
        EventPayload::Live(LiveEventPayload::LlmRetrying {
            attempt,
            max_retries,
            ..
        }) => {
            state.status_text = format!("Reconnecting · {attempt}/{max_retries}");
        },
        EventPayload::Live(LiveEventPayload::LlmRetryRecovered) => {
            state.status_text = "Thinking".to_string();
        },
        EventPayload::Durable(DurableEventPayload::UserMessage { .. }) => {
            // User message is optimistically pushed into transcript upon submit.
        },
        EventPayload::Live(LiveEventPayload::AssistantMessageStarted { .. }) => {
            // Defer creating the transcript entry until text/reasoning arrives,
            // so pure tool-call turns never leave blank assistant cards.
            state.status_text = "Thinking".to_string();
        },
        EventPayload::Live(LiveEventPayload::AssistantMessageDelta {
            message_id,
            delta: AssistantDelta::Text(chunk),
        }) => {
            let entry = state.transcript.ensure_assistant_mut(message_id.as_str());
            entry.text.push_str(chunk);
            state.status_text = "Responding".to_string();
        },
        EventPayload::Live(LiveEventPayload::AssistantMessageDelta {
            message_id,
            delta: AssistantDelta::Reasoning(chunk),
        }) => {
            let entry = state.transcript.ensure_assistant_mut(message_id.as_str());
            entry.reasoning.push_str(chunk);
            entry.reasoning_revision = entry.reasoning_revision.wrapping_add(1);
            state.status_text = "Thinking".to_string();
        },
        EventPayload::Durable(DurableEventPayload::AssistantMessage {
            message_id,
            text,
            reasoning_content,
            ..
        }) => {
            state.transcript.finalize_assistant(
                message_id.as_str(),
                text,
                reasoning_content.as_deref(),
            );
        },
        EventPayload::Durable(DurableEventPayload::TokenUsageRecorded {
            usage,
            model_context_window,
        }) => {
            if let Some(used) = usage.context_tokens_after_response() {
                state.context_used_tokens = used;
            }
            if *model_context_window > 0 {
                state.context_window_tokens = *model_context_window as u64;
            }
        },
        EventPayload::Live(LiveEventPayload::ToolCallPreviewStarted {
            call_id, tool_name, ..
        }) => {
            state
                .tool_names
                .insert(call_id.to_string(), tool_name.clone());
            let summary = summarize_tool_call(tool_name, None);
            let card =
                state
                    .transcript
                    .ensure_tool_mut(call_id.as_str(), tool_name, summary.clone());
            card.status = ToolStatus::Preparing;
            state.status_text = format!("Preparing {summary}");
        },
        EventPayload::Durable(DurableEventPayload::ToolCallRequested {
            call_id,
            tool_name,
            arguments,
            ..
        }) => {
            state
                .tool_names
                .insert(call_id.to_string(), tool_name.clone());
            let parsed = parse_tool_arguments(arguments).ok();
            let summary = summarize_tool_call(tool_name, parsed.as_ref());
            let card =
                state
                    .transcript
                    .ensure_tool_mut(call_id.as_str(), tool_name, summary.clone());
            card.summary = summary.clone();
            if let Some(val) = parsed.as_ref()
                && tool_name == "upsertSessionPlan"
                && let Some(plan) = val.get("content").and_then(Value::as_str)
            {
                card.plan_content = Some(plan.to_string());
            }
            state.status_text = format!("Pending {summary}");
        },
        EventPayload::Durable(DurableEventPayload::ToolApprovalRequested {
            call_id,
            tool_name,
            prompt,
            rule_key,
            arguments,
            ..
        }) => {
            state
                .tool_names
                .insert(call_id.to_string(), tool_name.clone());
            let summary = summarize_tool_call(tool_name, Some(arguments));
            let card = state
                .transcript
                .ensure_tool_mut(call_id.as_str(), tool_name, summary);
            card.status = ToolStatus::PendingApproval;
            let arguments_preview = format_arguments_preview(arguments);

            state.enqueue_approval(ApprovalModal {
                call_id: call_id.to_string(),
                tool_name: tool_name.clone(),
                prompt: prompt.clone(),
                rule_key: rule_key.clone(),
                arguments_preview,
                selected: 0,
            });
            state.status_text = format!("Approval required · {tool_name}");
        },
        EventPayload::Durable(DurableEventPayload::ToolApprovalResolved { call_id, .. }) => {
            state.resolve_approval_modal(call_id.as_str());
            if let Some(card) = state.transcript.tool_mut(call_id.as_str())
                && card.status == ToolStatus::PendingApproval
            {
                card.status = ToolStatus::Running;
            }
        },
        EventPayload::Live(LiveEventPayload::ToolExecutionStarted { call_id, tool_name }) => {
            state
                .tool_names
                .insert(call_id.to_string(), tool_name.clone());
            let summary = summarize_tool_call(tool_name, None);
            let card = state
                .transcript
                .ensure_tool_mut(call_id.as_str(), tool_name, summary);
            card.status = ToolStatus::Running;
            state.status_text = format!("Running {}", card.display_name);
        },
        EventPayload::Live(LiveEventPayload::ToolOutputDelta { call_id, delta, .. }) => {
            if let Some(card) = state.transcript.tool_mut(call_id.as_str()) {
                card.append_live_output(delta);
                state.status_text = format!("Streaming {}", card.display_name);
            }
        },
        EventPayload::Live(LiveEventPayload::ToolCallPreviewDiscarded { call_id }) => {
            state.tool_names.remove(call_id.as_str());
            if let Some(card) = state.transcript.tool_mut(call_id.as_str()) {
                card.status = ToolStatus::Cancelled;
            }
            cleanup_child_mapping(state, call_id.as_str());
        },
        EventPayload::Durable(DurableEventPayload::ToolCallSettled {
            call_id,
            outcome,
            result,
        }) => {
            let tool_name = state
                .tool_names
                .remove(call_id.as_str())
                .or_else(|| {
                    state
                        .transcript
                        .tool_mut(call_id.as_str())
                        .map(|c| c.tool_name.clone())
                })
                .unwrap_or_else(|| "tool".to_string());
            let result_summary = summarize_tool_result(&tool_name, result);
            let card = state.transcript.ensure_tool_mut(
                call_id.as_str(),
                &tool_name,
                result_summary.clone(),
            );

            card.duration_ms = result.duration_ms;
            card.diff = extract_diff_data(result);
            if let Some(plan) = result.metadata.get("planContent").and_then(Value::as_str)
                && !plan.trim().is_empty()
            {
                card.plan_content = Some(plan.to_string());
            }

            let failed = outcome.settled_call_failed(result);
            card.status = match outcome {
                ToolCallOutcome::Cancelled => ToolStatus::Cancelled,
                ToolCallOutcome::Failed | ToolCallOutcome::Interrupted => ToolStatus::Failed,
                ToolCallOutcome::Completed if failed => ToolStatus::Failed,
                ToolCallOutcome::Completed => ToolStatus::Completed,
            };

            if card.status == ToolStatus::Failed {
                let err_text = result
                    .error
                    .clone()
                    .filter(|e| !e.trim().is_empty())
                    .unwrap_or_else(|| result.content.clone());
                card.error = Some(err_text);
            }
            card.final_content = result.content.clone();
            if !result_summary.is_empty() {
                let keep_call_context =
                    matches!(tool_name.as_str(), "shell" | "shell_poll" | "grep" | "glob")
                        && !card.summary.is_empty()
                        && card.summary != card.display_name
                        && card.summary != result_summary;
                if keep_call_context {
                    card.summary = format!("{} · {result_summary}", card.summary);
                } else {
                    card.summary = result_summary;
                }
            }
            cleanup_child_mapping(state, call_id.as_str());
            state.status_text = if state.is_streaming {
                "Working".to_string()
            } else {
                "Ready".to_string()
            };
        },
        EventPayload::Durable(DurableEventPayload::AgentSessionSpawned {
            child_session_id,
            agent_name,
            task,
            tool_call_id,
            ..
        }) => {
            if let Some(call_id) = tool_call_id {
                state
                    .child_session_map
                    .insert(child_session_id.to_string(), call_id.to_string());
                let card = state.transcript.ensure_tool_mut(
                    call_id.as_str(),
                    "agent",
                    format!("{agent_name}: {}", first_line_preview(task, 56)),
                );
                card.display_name = format!("Subagent({agent_name})");
                card.status = ToolStatus::Running;
            } else {
                state.transcript.push_notice(
                    format!("Subagent({agent_name})"),
                    first_line_preview(task, 80),
                    NoticeTone::Info,
                );
            }
            state.status_text = format!("Subagent · {agent_name}");
        },
        EventPayload::Durable(DurableEventPayload::AgentSessionSettled {
            child_session_id,
            outcome,
        }) => {
            let owning_call = state.child_session_map.remove(child_session_id.as_str());
            if owning_call.is_none() {
                match outcome {
                    AgentSessionOutcome::Completed { summary } => {
                        state.transcript.push_notice(
                            "Subagent",
                            first_line_preview(summary, 90),
                            NoticeTone::Success,
                        );
                    },
                    AgentSessionOutcome::Failed { error } => {
                        state.transcript.push_notice(
                            "Subagent failed",
                            first_line_preview(error, 90),
                            NoticeTone::Error,
                        );
                    },
                }
            }
        },
        EventPayload::Live(LiveEventPayload::CompactionStarted) => {
            state.status_text = "Compacting context…".to_string();
        },
        EventPayload::Live(LiveEventPayload::CompactionEnded { outcome }) => match outcome {
            CompactionOutcome::Completed { messages_removed } => {
                state.transcript.push_notice(
                    "Context compacted",
                    format!(
                        "Summarized conversation history (removed {messages_removed} messages)"
                    ),
                    NoticeTone::Success,
                );
                state.status_text = if state.is_streaming {
                    "Thinking".to_string()
                } else {
                    "Ready".to_string()
                };
            },
            CompactionOutcome::Skipped { reason } => {
                state.show_toast(
                    format!("Compaction skipped: {}", first_line_preview(reason, 60)),
                    NoticeTone::Info,
                );
            },
            CompactionOutcome::Failed { reason } => {
                state.show_error(format!(
                    "Compaction failed: {}",
                    first_line_preview(reason, 100)
                ));
            },
        },
        EventPayload::Durable(DurableEventPayload::RecapGenerated { text, .. }) => {
            state
                .transcript
                .push_notice("Session recap", text.clone(), NoticeTone::Info);
            state.status_text = "Ready".to_string();
        },
        EventPayload::Durable(DurableEventPayload::ModelIdChanged { model_id }) => {
            state.model_name = model_id.clone();
        },
        EventPayload::Durable(DurableEventPayload::SessionModelConfigured {
            selection: Some(selection),
        }) => {
            state.model_name = selection.model_id.clone();
        },
        EventPayload::Durable(DurableEventPayload::ErrorOccurred { message, .. })
        | EventPayload::Live(LiveEventPayload::ErrorOccurred { message, .. }) => {
            state.show_error(message.clone());
        },
        _ => {},
    }
}

fn apply_child_session_event(state: &mut AppState, parent_call_id: &str, event: &Event) {
    match &event.payload {
        EventPayload::Durable(DurableEventPayload::ToolCallRequested {
            call_id,
            tool_name,
            ..
        }) => {
            state
                .tool_names
                .insert(call_id.to_string(), tool_name.clone());
        },
        EventPayload::Live(LiveEventPayload::ToolExecutionStarted { tool_name, .. }) => {
            state.status_text = format!("Subagent → {tool_name}");
        },
        EventPayload::Durable(DurableEventPayload::ToolCallSettled {
            call_id,
            result,
            outcome,
        }) => {
            let tool_name = state
                .tool_names
                .remove(call_id.as_str())
                .unwrap_or_else(|| "tool".to_string());
            let failed = outcome.settled_call_failed(result);
            let summary = match outcome {
                ToolCallOutcome::Completed => summarize_tool_result(&tool_name, result),
                ToolCallOutcome::Failed | ToolCallOutcome::Interrupted => {
                    first_line_preview(&result.content, 72)
                },
                ToolCallOutcome::Cancelled => {
                    format!("cancelled: {}", first_line_preview(&result.content, 56))
                },
            };
            if let Some(card) = state.transcript.tool_mut(parent_call_id) {
                card.child_steps.push(ChildAgentStep {
                    tool_name,
                    summary,
                    failed,
                });
            }
        },
        EventPayload::Durable(DurableEventPayload::ErrorOccurred { message, .. })
        | EventPayload::Live(LiveEventPayload::ErrorOccurred { message, .. }) => {
            if let Some(card) = state.transcript.tool_mut(parent_call_id) {
                card.child_steps.push(ChildAgentStep {
                    tool_name: "error".to_string(),
                    summary: first_line_preview(message, 80),
                    failed: true,
                });
            }
        },
        _ => {},
    }
}

fn cleanup_child_mapping(state: &mut AppState, call_id: &str) {
    state
        .child_session_map
        .retain(|_, mapped_call_id| mapped_call_id != call_id);
}

/// Rebuilds the structured transcript from a resumed session read model.
fn apply_session_resumed(state: &mut AppState, session_id: &str, read_model: &SessionReadModel) {
    state.active_session_id = Some(session_id.to_string());
    state.set_working_dir(read_model.identity.working_dir.clone());
    state.model_name = read_model.identity.model_id.clone();
    state.is_streaming = false;
    state.context_used_tokens = 0;
    state.context_window_tokens = 0;
    state.modal = None;
    state.pending_approvals.clear();
    state.tool_names.clear();
    state.child_session_map.clear();
    state.transcript.clear();
    state.jump_to_latest();

    walk_sequenced_messages(
        &read_model.model_context.messages,
        TranscriptWalkOptions {
            skip_synthetic: false,
            distinguish_compact_summary: true,
        },
        |item| match item {
            TranscriptItem::CompactSummary { message, .. } => {
                let body = message
                    .content
                    .iter()
                    .map(LlmContent::to_display_text)
                    .collect::<String>();
                state
                    .transcript
                    .push_notice("Compacted summary", body, NoticeTone::Info);
            },
            TranscriptItem::System { message, .. } => {
                let body = message
                    .content
                    .iter()
                    .map(LlmContent::to_display_text)
                    .collect::<String>();
                if !body.trim().is_empty() {
                    state
                        .transcript
                        .push_notice("System", body, NoticeTone::Info);
                }
            },
            TranscriptItem::User { message, .. } => {
                let mut text = String::new();
                let mut attachments = Vec::new();
                for part in &message.content {
                    match part {
                        LlmContent::Image { .. } => attachments.push("image".to_string()),
                        other => text.push_str(&other.to_display_text()),
                    }
                }
                if !text.trim().is_empty() || !attachments.is_empty() {
                    state.transcript.push_user(text, attachments);
                }
            },
            TranscriptItem::AssistantMessage { index, message, .. } => {
                let mut text = String::new();
                for part in &message.content {
                    if !matches!(part, LlmContent::ToolCall { .. }) {
                        text.push_str(&part.to_display_text());
                    }
                }
                let reasoning = message.reasoning_content.clone().unwrap_or_default();
                if !text.trim().is_empty() || !reasoning.trim().is_empty() {
                    state.transcript.push_completed_assistant(
                        format!("resumed-{index}"),
                        reasoning,
                        text,
                    );
                }
            },
            TranscriptItem::ToolCall {
                call_id,
                name,
                arguments,
                ..
            } => {
                let summary = summarize_tool_call(name, Some(arguments));
                let card = state.transcript.ensure_tool_mut(call_id, name, summary);
                card.status = ToolStatus::Completed;
                if name == "upsertSessionPlan"
                    && let Some(plan) = arguments.get("content").and_then(Value::as_str)
                {
                    card.plan_content = Some(plan.to_string());
                }
            },
            TranscriptItem::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } => {
                if let Some(card) = state.transcript.tool_mut(tool_call_id) {
                    card.final_content = content.to_owned();
                    card.status = if is_error {
                        card.error = Some(content.to_owned());
                        ToolStatus::Failed
                    } else {
                        ToolStatus::Completed
                    };
                } else {
                    let tone = if is_error {
                        NoticeTone::Error
                    } else {
                        NoticeTone::Info
                    };
                    state
                        .transcript
                        .push_notice("Tool", content.to_owned(), tone);
                }
            },
            TranscriptItem::UnstructuredTool { .. } => {},
        },
    );

    state.status_text = format!("Resumed {}", short_id(session_id));
    state.show_toast(
        format!("Resumed session {}", short_id(session_id)),
        NoticeTone::Success,
    );
}

fn format_arguments_preview(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn ready_status(reason: &TurnEndReason) -> String {
    match reason {
        TurnEndReason::Completed { finish_reason } if finish_reason.as_str() == "stop" => {
            "Ready".to_string()
        },
        TurnEndReason::Completed { finish_reason } => format!("Ready · {finish_reason}"),
        TurnEndReason::Failed { .. } => "Ready · error".to_string(),
        TurnEndReason::Cancelled { .. } => "Ready · aborted".to_string(),
        TurnEndReason::Interrupted { .. } => "Ready · interrupted".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use astrcode_core::{
        event::{
            DurableEvent, DurableEventPayload, Event, LiveEvent, LiveEventPayload,
            ParentSessionRef, PersistedSystemPrompt, SessionStarted, StoredEvent,
            SystemPromptSource, TurnCompletionReason,
        },
        llm::LlmTokenUsage,
        permission::ApprovalSource,
        tool::{SessionToolSelection, ToolResult},
        types::SessionId,
    };

    use super::*;
    use crate::tui::{state::ActiveModal, transcript::TranscriptEntry};

    fn test_system_prompt() -> PersistedSystemPrompt {
        PersistedSystemPrompt {
            prompt: astrcode_core::event::RenderedSystemPrompt::dynamic_only("system"),
            extra_system_prompt: None,
            source: SystemPromptSource::Native,
        }
    }

    fn send_durable(state: &mut AppState, session_id: &str, payload: DurableEventPayload) {
        let ev: Event = StoredEvent::new(
            1,
            DurableEvent::turn(SessionId::new(session_id), "t1".into(), payload),
        )
        .into();
        let notif =
            RuntimeStreamEvent::Notification(Arc::new(RuntimeNotification::Event(Arc::new(ev))));
        apply_runtime_event(state, &notif);
    }

    fn send_live(state: &mut AppState, session_id: &str, payload: LiveEventPayload) {
        let ev: Event = LiveEvent::turn(SessionId::new(session_id), "t1".into(), payload).into();
        let notif =
            RuntimeStreamEvent::Notification(Arc::new(RuntimeNotification::Event(Arc::new(ev))));
        apply_runtime_event(state, &notif);
    }

    #[test]
    fn child_session_started_never_hijacks_active_session() {
        let mut state = AppState::new();
        send_durable(
            &mut state,
            "root-1",
            DurableEventPayload::SessionStarted(SessionStarted {
                working_dir: ".".into(),
                model_id: "grok-code".into(),
                model_override: None,
                parent: None,
                tool_selection: SessionToolSelection::default(),
                source_extension: None,
                initial_system_prompt: test_system_prompt(),
            }),
        );
        assert_eq!(state.active_session_id.as_deref(), Some("root-1"));

        send_durable(
            &mut state,
            "child-1",
            DurableEventPayload::SessionStarted(SessionStarted {
                working_dir: ".".into(),
                model_id: "grok-mini".into(),
                model_override: None,
                parent: Some(ParentSessionRef {
                    session_id: SessionId::new("root-1"),
                }),
                tool_selection: SessionToolSelection::default(),
                source_extension: None,
                initial_system_prompt: test_system_prompt(),
            }),
        );
        assert_eq!(state.active_session_id.as_deref(), Some("root-1"));
        assert_eq!(state.model_name, "grok-code");
    }

    #[test]
    fn token_usage_updates_context_meter_and_reasoning_populates_entry() {
        let mut state = AppState::new();
        state.active_session_id = Some("s1".into());

        send_durable(
            &mut state,
            "s1",
            DurableEventPayload::TokenUsageRecorded {
                usage: LlmTokenUsage {
                    input_tokens: Some(12_000),
                    output_tokens: Some(4_000),
                    total_tokens: Some(16_000),
                    ..Default::default()
                },
                model_context_window: 200_000,
            },
        );
        assert_eq!(state.context_used_tokens, 16_000);
        assert_eq!(state.context_window_tokens, 200_000);
        assert_eq!(state.context_usage_percent(), Some(8));

        send_live(
            &mut state,
            "s1",
            LiveEventPayload::AssistantMessageStarted {
                message_id: "m1".into(),
            },
        );
        send_live(
            &mut state,
            "s1",
            LiveEventPayload::AssistantMessageDelta {
                message_id: "m1".into(),
                delta: AssistantDelta::Reasoning("thinking step".into()),
            },
        );
        send_live(
            &mut state,
            "s1",
            LiveEventPayload::AssistantMessageDelta {
                message_id: "m1".into(),
                delta: AssistantDelta::Text("final answer".into()),
            },
        );
        send_durable(
            &mut state,
            "s1",
            DurableEventPayload::AssistantMessage {
                message_id: "m1".into(),
                text: "final answer".into(),
                reasoning_content: Some("thinking step".into()),
                thinking_blocks: Vec::new(),
                outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
            },
        );

        assert_eq!(state.transcript.entries().len(), 1);
        match &state.transcript.entries()[0] {
            TranscriptEntry::Assistant(entry) => {
                assert_eq!(entry.reasoning, "thinking step");
                assert_eq!(entry.text, "final answer");
                assert!(!entry.streaming);
            },
            other => panic!("expected Assistant entry, got {other:?}"),
        }
    }

    #[test]
    fn tool_approval_and_settlement_update_modal_and_card_diff() {
        let mut state = AppState::new();
        state.active_session_id = Some("s1".into());

        send_durable(
            &mut state,
            "s1",
            DurableEventPayload::ToolApprovalRequested {
                call_id: "c1".into(),
                tool_name: "edit".into(),
                prompt: "Allow editing src/main.rs?".into(),
                rule_key: Some("edit:src/main.rs".into()),
                source: ApprovalSource::Core,
                arguments: serde_json::json!({ "path": "src/main.rs" }),
            },
        );
        assert!(matches!(state.modal, Some(ActiveModal::Approval(_))));

        // Second concurrent approval queues behind the first instead of overwriting it.
        send_durable(
            &mut state,
            "s1",
            DurableEventPayload::ToolApprovalRequested {
                call_id: "c2".into(),
                tool_name: "shell".into(),
                prompt: "Allow running git status?".into(),
                rule_key: Some("shell:git".into()),
                source: ApprovalSource::Core,
                arguments: serde_json::json!({ "command": "git status" }),
            },
        );
        assert!(matches!(
            &state.modal,
            Some(ActiveModal::Approval(modal)) if modal.call_id == "c1"
        ));
        assert_eq!(state.pending_approvals.len(), 1);

        send_durable(
            &mut state,
            "s1",
            DurableEventPayload::ToolApprovalResolved {
                call_id: "c1".into(),
                decision: astrcode_core::permission::ApprovalDecision::AllowOnce,
                detail: None,
            },
        );
        assert!(matches!(
            &state.modal,
            Some(ActiveModal::Approval(modal)) if modal.call_id == "c2"
        ));

        send_durable(
            &mut state,
            "s1",
            DurableEventPayload::ToolApprovalResolved {
                call_id: "c2".into(),
                decision: astrcode_core::permission::ApprovalDecision::AllowOnce,
                detail: None,
            },
        );
        assert!(state.modal.is_none());

        let mut metadata = BTreeMap::new();
        metadata.insert(
            "diff".into(),
            Value::String("--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1 +1 @@\n-old\n+new\n".into()),
        );
        send_durable(
            &mut state,
            "s1",
            DurableEventPayload::ToolCallSettled {
                call_id: "c1".into(),
                outcome: ToolCallOutcome::Completed,
                result: ToolResult {
                    content: "edited".into(),
                    is_error: false,
                    error: None,
                    metadata,
                    duration_ms: Some(15),
                },
            },
        );

        let card = state.transcript.tool_mut("c1").unwrap();
        assert_eq!(card.status, ToolStatus::Completed);
        assert_eq!(card.diff.as_ref().unwrap().insertions, 1);
        assert_eq!(card.diff.as_ref().unwrap().deletions, 1);

        send_durable(
            &mut state,
            "s1",
            DurableEventPayload::TurnEnded {
                reason: TurnEndReason::Completed {
                    finish_reason: TurnCompletionReason::Stop,
                },
            },
        );
        assert_eq!(state.status_text, "Ready");
    }

    #[test]
    fn shell_settlement_preserves_command_and_component_token_accounting() {
        let mut state = AppState::new();
        state.active_session_id = Some("s1".into());

        // Component-style usage without total_tokens (e.g. Anthropic cache tokens).
        send_durable(
            &mut state,
            "s1",
            DurableEventPayload::TokenUsageRecorded {
                usage: LlmTokenUsage {
                    input_tokens: Some(1_000),
                    cached_input_tokens: Some(14_000),
                    cache_creation_input_tokens: Some(3_000),
                    input_accounting: Some(astrcode_core::llm::LlmInputTokenAccounting::Components),
                    output_tokens: Some(2_000),
                    total_tokens: None,
                    ..Default::default()
                },
                model_context_window: 200_000,
            },
        );
        assert_eq!(state.context_used_tokens, 20_000);
        assert_eq!(state.context_usage_percent(), Some(10));

        send_durable(
            &mut state,
            "s1",
            DurableEventPayload::ToolCallRequested {
                call_id: "c-sh".into(),
                provider_call_id: "p1".into(),
                tool_name: "shell".into(),
                arguments: r#"{"command":"cargo test -p astrcode-cli"}"#.into(),
            },
        );
        let mut metadata = BTreeMap::new();
        metadata.insert("exitCode".into(), Value::Number(0.into()));
        send_durable(
            &mut state,
            "s1",
            DurableEventPayload::ToolCallSettled {
                call_id: "c-sh".into(),
                outcome: ToolCallOutcome::Completed,
                result: ToolResult {
                    content: "ok".into(),
                    is_error: false,
                    error: None,
                    metadata,
                    duration_ms: Some(120),
                },
            },
        );

        let card = state.transcript.tool_mut("c-sh").unwrap();
        assert!(card.summary.contains("cargo test -p astrcode-cli"));
        assert!(card.summary.contains("exit 0"));
    }
}
