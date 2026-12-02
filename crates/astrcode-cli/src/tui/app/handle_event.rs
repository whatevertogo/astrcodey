//! Apply ClientNotification to App state.

use astrcode_core::event::{
    AgentSessionOutcome, AssistantDelta, CompactionOutcome, CustomEventData, DurableEventPayload,
    Event, EventPayload, LiveEventPayload, ToolCallOutcome, TurnEndReason,
};
use astrcode_protocol::events::{
    ClientNotification, KeybindingDto, SessionListItemDto, SessionSnapshot, SlashCommandInfoDto,
    UiRequestKind,
};

mod child_events;
mod tool_summary;

use child_events::{apply_child_session_event, is_tracked_child};
use tool_summary::{
    MAIN_SUMMARY_FORMAT, tool_call_summary, tool_completion_summary, truncate_first_line,
};

use super::App;
use crate::tui::{
    command::slash::SlashCommandSpec,
    ext::tool::ToolRenderCtx,
    render::inline_preview,
    store::transcript::{Message, MessageBody, MessageRole, ScrollbackEntry},
    streaming::controller::StreamController,
    tool_vocab::tool_display_name,
};

pub fn apply(app: &mut App, notification: &ClientNotification) {
    match notification {
        ClientNotification::Event(event) => apply_event(app, event),
        ClientNotification::SessionResumed {
            session_id,
            snapshot,
        } => {
            apply_session_resumed(app, session_id, snapshot);
        },
        ClientNotification::SessionList { sessions } => apply_session_list(app, sessions),
        ClientNotification::UiRequest {
            request_id,
            kind,
            message,
            options,
            ..
        } => apply_ui_request(app, request_id, kind, message, options.as_deref()),
        ClientNotification::Error { message, .. } => {
            app.show_error(message);
        },
        ClientNotification::ExtensionCommandList {
            commands,
            keybindings,
            status_items,
        } => {
            apply_extension_command_list(app, commands, keybindings, status_items);
        },
        ClientNotification::ExtensionCommandResult {
            command_name,
            content,
            is_error,
        } => {
            let role = if *is_error {
                MessageRole::Error
            } else {
                MessageRole::System
            };
            let label = if *is_error {
                "Error"
            } else {
                command_name.as_str()
            };
            app.push_message(role, label.into(), content.clone(), false, None);
        },
        ClientNotification::StatusItemUpdate { id, text } => {
            if text.is_empty() {
                app.status_items.remove(id);
            } else {
                app.status_items.insert(id.clone(), text.clone());
            }
        },
        ClientNotification::ExtensionRegistryChanged => {
            app.extension_commands.clear();
            app.extension_command_names.clear();
            app.keybindings.clear();
            app.status_items.clear();
            app.needs_extension_refresh = true;
            app.status_text = "Extension registry changed".into();
        },
        // TUI 已从 all_notifications 收到原始扩展事件，无需处理桌面端全局副本。
        ClientNotification::GlobalCustomEvent { .. } => {},
    }
}

fn apply_event(app: &mut App, event: &Event) {
    // 只处理当前活跃 session 的事件；子 session 的事件直接路由到 child_agent tracker。
    // 仅根会话（parent.is_none()）的 SessionStarted 允许切换 active_session_id。
    if let EventPayload::Durable(DurableEventPayload::SessionStarted(started)) = &event.payload {
        if started.parent.is_some() {
            if let Some(call_id) = app
                .child_session_map
                .get(event.session_id.as_str())
                .cloned()
            {
                apply_child_session_event(app, &call_id, event);
            }
            return;
        }
    } else if let Some(active) = &app.active_session_id
        && event.session_id.as_str() != active.as_str()
    {
        // 检查是否是已跟踪的子 session 事件
        if let Some(call_id) = app
            .child_session_map
            .get(event.session_id.as_str())
            .cloned()
        {
            apply_child_session_event(app, &call_id, event);
        }
        return;
    }
    let settled_name = match &event.payload {
        EventPayload::Durable(DurableEventPayload::ToolCallSettled { call_id, .. }) => {
            app.tool_names.remove(call_id.as_str())
        },
        _ => None,
    };
    let tool_name = settled_name.as_deref().unwrap_or("tool");
    match &event.payload {
        EventPayload::Durable(DurableEventPayload::SessionStarted(started)) => {
            app.active_session_id = Some(event.session_id.to_string());
            app.working_dir = started.working_dir.clone();
            app.model_name = started.model_id.clone();
            app.stream_states.clear();
            app.tool_names.clear();
            app.push_message(
                MessageRole::System,
                "Session".into(),
                format!("Created session {}", short_id(event.session_id.as_str())),
                false,
                None,
            );
            app.status_text = "Ready".into();
        },
        EventPayload::Durable(DurableEventPayload::TurnStarted) => {
            app.is_streaming = true;
            app.error = None;
            app.status_text = "Working".into();
        },
        EventPayload::Durable(DurableEventPayload::TurnEnded { reason }) => {
            app.is_streaming = false;
            app.status_text = ready_status(reason);
        },
        EventPayload::Live(LiveEventPayload::AgentRunStarted) => {
            app.is_streaming = true;
            app.status_text = "Agent running".into();
        },
        EventPayload::Live(LiveEventPayload::AgentRunEnded { reason }) => {
            app.is_streaming = false;
            app.status_text = ready_status(reason);
        },
        EventPayload::Live(LiveEventPayload::LlmRetrying {
            attempt,
            max_retries,
            ..
        }) => {
            app.status_text = format!("Reconnecting · {attempt}/{max_retries}");
        },
        EventPayload::Live(LiveEventPayload::LlmRetryRecovered) => {
            app.status_text = "Thinking".into();
        },
        EventPayload::Durable(DurableEventPayload::UserMessage { .. }) => {
            // Optimistically pushed on Enter; skip.
        },
        EventPayload::Live(LiveEventPayload::AssistantMessageStarted { message_id }) => {
            let width = app.content_width;
            app.stream_states
                .insert(message_id.to_string(), StreamController::new(Some(width)));
            // 不立刻写 StreamHeader，延迟到第一个 AssistantTextDelta 时再写，
            // 避免模型直接走 tool_call 时留下空块。
            app.push_message(
                MessageRole::Assistant,
                "Astrcode".into(),
                String::new(),
                true,
                Some(message_id.to_string()),
            );
            app.status_text = "Thinking".into();
            tracing::debug!(message_id = %message_id, "stream_open");
        },
        EventPayload::Live(LiveEventPayload::AssistantMessageDelta {
            message_id,
            delta: AssistantDelta::Text(delta),
        }) => {
            if let Some(ctrl) = app.stream_states.get_mut(message_id.as_str()) {
                // 第一次收到 text delta 时写入 StreamHeader
                if !ctrl.has_seen_delta() {
                    app.scrollback_queue
                        .push(ScrollbackEntry::AssistantStreamHeader);
                    app.status_text = "Working".into();
                }
                ctrl.push_delta(delta);
            }
            tracing::debug!(message_id = %message_id, len = delta.len(), "stream_chunk");
        },
        EventPayload::Durable(DurableEventPayload::AssistantMessage {
            message_id, text, ..
        }) => {
            let lines = if let Some(ctrl) = app.stream_states.remove(message_id.as_str()) {
                let mut ctrl = ctrl;
                ctrl.finalize(text)
            } else {
                Vec::new()
            };
            let has_visible_content = !lines.is_empty() || !text.trim().is_empty();
            for line in lines {
                app.scrollback_queue
                    .push(ScrollbackEntry::AssistantStreamText {
                        text: line.spans.iter().map(|s| s.content.as_ref()).collect(),
                    });
            }
            // Only add blank separator when there's visible content (avoid gaps between tool
            // calls when LLM returns empty text before issuing more tool calls).
            if has_visible_content {
                app.scrollback_queue.push(ScrollbackEntry::BlankLine);
            }
            if let Some(msg) = app.find_message_mut(message_id.as_str()) {
                msg.body.set_text(text.clone());
                msg.is_streaming = false;
            }
            tracing::debug!(message_id = %message_id, "stream_close");
        },
        EventPayload::Live(LiveEventPayload::AssistantMessageDelta {
            delta: AssistantDelta::Reasoning(delta),
            ..
        }) => {
            app.status_text = format!("Thinking · {}", delta);
        },
        EventPayload::Live(LiveEventPayload::ToolCallPreviewStarted {
            call_id, tool_name, ..
        }) => {
            // Codex style: only update status bar. Don't push to scrollback yet.
            // We track the tool internally for later completion display.
            app.status_text = format!("Preparing {}", tool_call_summary(tool_name, None));
            // Store a placeholder in messages so child-agent detection works.
            app.push_message(
                MessageRole::Tool,
                tool_display_name(tool_name).to_string(),
                String::new(),
                true,
                Some(call_id.to_string()),
            );
            // Remove the auto-pushed scrollback entry (we don't want streaming tools in
            // scrollback).
            app.scrollback_queue.retain(|e| {
                !matches!(e, ScrollbackEntry::Message(m) if m.key.as_deref() == Some(call_id.as_str()))
            });
            tracing::debug!(call_id = %call_id, tool = %tool_name, "tool_open");
        },
        EventPayload::Durable(DurableEventPayload::ToolApprovalRequested {
            call_id,
            tool_name,
            prompt,
            ..
        }) => {
            app.pending_tool_approval = Some(crate::tui::app::ToolApprovalPrompt {
                call_id: call_id.to_string(),
                tool_name: tool_name.clone(),
            });
            app.status_text = format!("⚠ Approval required: {tool_name} — y/n");
            app.push_message(
                MessageRole::System,
                "Approval".into(),
                format!(
                    "Tool `{tool_name}` requires approval:\n{prompt}\nPress y to allow once, n to \
                     deny."
                ),
                false,
                None,
            );
        },
        EventPayload::Durable(DurableEventPayload::ToolApprovalResolved { call_id, .. }) => {
            if app
                .pending_tool_approval
                .as_ref()
                .is_some_and(|pending| pending.call_id == call_id.as_str())
            {
                app.pending_tool_approval = None;
            }
        },
        EventPayload::Durable(DurableEventPayload::ToolCallRequested {
            call_id,
            tool_name,
            arguments,
            ..
        }) => {
            app.tool_names
                .insert(call_id.to_string(), tool_name.clone());
            app.status_text = format!(
                "Pending {}",
                tool_call_summary(
                    tool_name,
                    astrcode_core::tool::parse_tool_arguments(arguments)
                        .ok()
                        .as_ref()
                )
            );
        },
        EventPayload::Live(LiveEventPayload::ToolExecutionStarted { call_id, tool_name }) => {
            if tool_name == "agent" {
                app.child_agents.insert(
                    call_id.to_string(),
                    crate::tui::store::child_agent::ChildAgentTracker::default(),
                );
                app.scrollback_queue.push(ScrollbackEntry::StreamHeader);
            }

            app.status_text = format!("● Running {tool_name}");
        },
        EventPayload::Live(LiveEventPayload::ToolCallPreviewDiscarded { call_id }) => {
            close_tool_call_state(app, call_id.as_str());
        },
        EventPayload::Live(LiveEventPayload::ToolOutputDelta { .. }) => {
            // 父 session 的非 agent 工具输出——更新 status bar 即可。
            // 子 agent 的工具进度由 apply_child_session_event 直接处理。
            app.status_text = "● Receiving output".to_string();
        },
        EventPayload::Durable(DurableEventPayload::ToolCallSettled {
            call_id,
            result,
            outcome: ToolCallOutcome::Failed | ToolCallOutcome::Interrupted,
            ..
        }) => {
            close_tool_call_state(app, call_id.as_str());
            app.push_message(
                MessageRole::Error,
                tool_display_name(tool_name).to_string(),
                format!(
                    "✗ Execution failed: {}",
                    truncate_first_line(&result.content, 100)
                ),
                false,
                None,
            );
            app.status_text = "Ready".into();
            tracing::debug!(call_id = %call_id, tool = %tool_name, "tool_failed");
        },
        EventPayload::Durable(DurableEventPayload::ToolCallSettled {
            call_id,
            result,
            outcome: ToolCallOutcome::Cancelled,
            ..
        }) => {
            close_tool_call_state(app, call_id.as_str());
            app.push_message(
                MessageRole::Tool,
                tool_display_name(tool_name).to_string(),
                format!("○ Cancelled: {}", truncate_first_line(&result.content, 100)),
                false,
                None,
            );
            app.status_text = "Ready".into();
            tracing::debug!(call_id = %call_id, tool = %tool_name, "tool_cancelled");
        },
        EventPayload::Durable(DurableEventPayload::ToolCallSettled {
            call_id, result, ..
        }) => {
            // Codex style: show one compact line in scrollback for the completed tool.
            // Format: "● Ran <command>" or "✗ <error>" or "● Task completed"
            close_tool_call_state(app, call_id.as_str());

            if tool_name == "agent" {
                let summary = if result.is_error {
                    format!(
                        "✗ Task failed: {}",
                        truncate_first_line(&result.content, 80)
                    )
                } else if result.content.trim().is_empty() {
                    "● Task completed".into()
                } else {
                    format!(
                        "● Task completed — {}",
                        truncate_first_line(&result.content, 60)
                    )
                };
                app.push_message(
                    if result.is_error {
                        MessageRole::Error
                    } else {
                        MessageRole::Tool
                    },
                    "Task".into(),
                    summary,
                    false,
                    None,
                );
            } else if result.is_error {
                // Error: always show.
                let err = result
                    .error
                    .clone()
                    .filter(|e| !e.trim().is_empty())
                    .unwrap_or_else(|| result.content.clone());
                app.push_message(
                    MessageRole::Error,
                    tool_display_name(tool_name).to_string(),
                    format!("✗ {}", truncate_first_line(&err, 100)),
                    false,
                    None,
                );
            } else {
                // Try custom tool renderer for rich display: exact tool name first,
                // then the presentation intent declared in result metadata.
                let renderer = app.tool_renderers.get(tool_name).or_else(|| {
                    crate::tui::ext::builtin::intent_renderer_name(result)
                        .and_then(|name| app.tool_renderers.get(name))
                });
                if let Some(renderer) = renderer {
                    let ctx = ToolRenderCtx { tool_name };
                    if let Some(spec) = renderer.render_result(result, &ctx) {
                        let fallback =
                            tool_completion_summary(tool_name, result, &MAIN_SUMMARY_FORMAT);
                        app.push_rendered_message(
                            MessageRole::Tool,
                            tool_display_name(tool_name).to_string(),
                            spec,
                            fallback,
                            false,
                            None,
                        );
                        app.status_text = "Ready".into();
                        tracing::debug!(call_id = %call_id, tool = %tool_name, "tool_rendered");
                        return;
                    }
                }
                // Fallback: compact one-line summary (codex style).
                let summary = tool_completion_summary(tool_name, result, &MAIN_SUMMARY_FORMAT);
                app.push_message(
                    MessageRole::Tool,
                    tool_display_name(tool_name).to_string(),
                    summary,
                    false,
                    None,
                );
            }

            app.status_text = "Ready".into();
            tracing::debug!(call_id = %call_id, tool = %tool_name, is_error = result.is_error, "tool_close");
        },
        EventPayload::Live(LiveEventPayload::CompactionStarted) => {
            app.is_compacting = true;
            app.push_message(
                MessageRole::System,
                "Compacting".into(),
                "Compacting context...".into(),
                true,
                Some("compaction".into()),
            );
            app.status_text = "Compacting...".into();
        },
        EventPayload::Live(LiveEventPayload::CompactionEnded { outcome }) => {
            app.is_compacting = false;

            // 移除流式压缩占位消息
            if let Some(idx) = app
                .messages
                .iter()
                .position(|m| m.key.as_deref() == Some("compaction"))
            {
                app.messages.remove(idx);
            }

            match outcome {
                CompactionOutcome::Completed { messages_removed } => {
                    app.push_message(
                        MessageRole::System,
                        "Compacted".into(),
                        format!("Compacted (removed {} messages)", messages_removed),
                        false,
                        None,
                    );
                    app.status_text = if app.is_streaming {
                        "Thinking".into()
                    } else {
                        "Ready".into()
                    };
                },
                CompactionOutcome::Skipped { reason } => {
                    app.status_text = if app.is_streaming {
                        "Thinking".into()
                    } else {
                        format!("Compaction skipped · {}", truncate_first_line(reason, 60))
                    };
                },
                CompactionOutcome::Failed { reason } => {
                    app.push_message(
                        MessageRole::Error,
                        "Compaction".into(),
                        format!("Compaction failed: {}", truncate_first_line(reason, 100)),
                        false,
                        None,
                    );
                    app.status_text = if app.is_streaming {
                        "Thinking".into()
                    } else {
                        "Ready · compaction failed".into()
                    };
                },
            }
        },
        EventPayload::Durable(DurableEventPayload::ErrorOccurred { message, .. })
        | EventPayload::Live(LiveEventPayload::ErrorOccurred { message, .. }) => {
            app.show_error(message);
        },
        EventPayload::Durable(DurableEventPayload::RecapGenerated { text, .. }) => {
            app.push_message(
                MessageRole::System,
                "Recap".into(),
                text.clone(),
                false,
                None,
            );
            app.status_text = "Ready".into();
        },
        EventPayload::Durable(DurableEventPayload::ModelIdChanged { model_id }) => {
            app.model_name = model_id.clone();
        },
        EventPayload::Durable(DurableEventPayload::SessionModelConfigured { selection }) => {
            if let Some(selection) = selection {
                app.model_name = selection.model_id.clone();
            }
        },
        EventPayload::Durable(DurableEventPayload::AgentSessionSpawned {
            child_session_id,
            agent_name,
            task,
            tool_call_id,
            ..
        }) => {
            let short_task = truncate_first_line(task, 60);
            app.push_message(
                MessageRole::System,
                format!("Agent({agent_name})"),
                short_task,
                false,
                None,
            );
            app.status_text = format!("● Agent: {agent_name}");

            if let Some(tool_call_id) = tool_call_id {
                app.child_session_map
                    .insert(child_session_id.to_string(), tool_call_id.to_string());
            }
        },
        EventPayload::Durable(DurableEventPayload::AgentSessionSettled {
            child_session_id,
            outcome: AgentSessionOutcome::Completed { summary },
        }) => {
            let was_tracked_child = is_tracked_child(app, child_session_id.as_str());
            let short_summary = truncate_first_line(summary, 60);
            if !was_tracked_child {
                app.push_message(
                    MessageRole::Tool,
                    "Agent".into(),
                    format!("● Done — {short_summary}"),
                    false,
                    None,
                );
            }
            app.child_session_map.remove(child_session_id.as_str());
            app.status_text = "Ready".into();
        },
        EventPayload::Durable(DurableEventPayload::AgentSessionSettled {
            child_session_id,
            outcome: AgentSessionOutcome::Failed { error },
        }) => {
            let was_tracked_child = is_tracked_child(app, child_session_id.as_str());
            if !was_tracked_child {
                app.push_message(
                    MessageRole::Error,
                    "Agent".into(),
                    format!("✗ {}", truncate_first_line(error, 80)),
                    false,
                    None,
                );
            }
            app.child_session_map.remove(child_session_id.as_str());
        },
        _ => {
            if let Some(custom_event) = event.payload.custom_event() {
                apply_custom_event(app, custom_event);
            }
        },
    }
}

fn close_tool_call_state(app: &mut App, call_id: &str) {
    if let Some(index) = app
        .messages
        .iter()
        .rposition(|message| message.key.as_deref() == Some(call_id))
    {
        app.messages.remove(index);
    }
    if let Some(mut tracker) = app.child_agents.remove(call_id) {
        tracker.flush_on_completion(&mut app.scrollback_queue);
    }
    app.child_session_map
        .retain(|_, mapped_call_id| mapped_call_id != call_id);
}

fn apply_custom_event(app: &mut App, custom_event: &CustomEventData) {
    let name = &custom_event.event_type;
    let fallback = format!(
        "[{name}] {}",
        inline_preview(&custom_event.payload.to_string(), 80)
    );
    let body = MessageBody::with_custom(name.clone(), custom_event.payload.clone(), fallback);
    let message = Message {
        role: MessageRole::System,
        label: name.clone(),
        body,
        is_streaming: false,
        key: None,
    };
    app.scrollback_queue
        .push(ScrollbackEntry::Message(Box::new(message.clone())));
    app.messages.push(message);
}

fn apply_session_resumed(app: &mut App, session_id: &str, snapshot: &SessionSnapshot) {
    app.active_session_id = Some(session_id.to_string());
    app.working_dir = snapshot.working_dir.clone();
    app.messages.clear();
    app.needs_terminal_reset = true;
    app.stream_states.clear();
    app.tool_names.clear();
    app.child_agents.clear();
    app.child_session_map.clear();
    // 重置 compacting 状态，防止状态不一致
    app.is_compacting = false;

    for message in &snapshot.messages {
        let role = match message.role {
            astrcode_protocol::wire::MessageRoleDto::System => MessageRole::System,
            astrcode_protocol::wire::MessageRoleDto::User => MessageRole::User,
            astrcode_protocol::wire::MessageRoleDto::Assistant => MessageRole::Assistant,
            astrcode_protocol::wire::MessageRoleDto::Tool => MessageRole::Tool,
        };

        let label = if message.is_compact_summary {
            "Compacted"
        } else {
            match &role {
                MessageRole::User => "You",
                MessageRole::Assistant => "Astrcode",
                MessageRole::System => "System",
                MessageRole::Tool => "Tool",
                MessageRole::Error => "Error",
            }
        };

        app.push_message(role, label.into(), message.content.clone(), false, None);
    }
    app.status_text = format!("Resumed {}", short_id(session_id));
    tracing::debug!(session_id = %session_id, messages = snapshot.messages.len(), "resume_snapshot");
}

fn apply_session_list(app: &mut App, sessions: &[SessionListItemDto]) {
    use crate::tui::app::SessionEntry;
    app.available_sessions = sessions
        .iter()
        .map(|s| {
            let title = s
                .title
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .map(|text| inline_preview(text, 60))
                .unwrap_or_else(|| short_id(&s.session_id).to_string());
            SessionEntry {
                session_id: s.session_id.clone(),
                title,
                working_dir: s.working_dir.clone(),
                is_child: s.parent_session_id.is_some(),
                last_active_at: s.last_active_at.clone(),
            }
        })
        .collect();
    app.status_text = format!("{} session(s)", sessions.len());

    // 如果 session_picker 处于打开状态，刷新 picker 内容（仅当前项目的 session）
    if app.session_picker.is_some() {
        app.open_session_picker();
    }
}

fn apply_ui_request(
    app: &mut App,
    request_id: &str,
    kind: &UiRequestKind,
    message: &str,
    options: Option<&[String]>,
) {
    match (kind, options) {
        (UiRequestKind::Select, Some(options)) if !options.is_empty() => {
            app.open_ui_picker(
                request_id.to_string(),
                message.to_string(),
                options.to_vec(),
            );
        },
        _ => {
            app.status_text = message.to_string();
        },
    }
}

fn apply_extension_command_list(
    app: &mut App,
    commands: &[SlashCommandInfoDto],
    keybindings: &[KeybindingDto],
    status_items: &[astrcode_protocol::events::StatusItemInfoDto],
) {
    app.extension_commands = commands
        .iter()
        .map(|info| SlashCommandSpec {
            name: info.name.clone(),
            usage: format!("/{}", info.name),
            description: info.description.clone(),
            needs_argument: info.needs_argument,
        })
        .collect();
    app.extension_command_names = app
        .extension_commands
        .iter()
        .map(|cmd| cmd.name.clone())
        .collect();
    // 注册插件快捷键
    app.keybindings = keybindings
        .iter()
        .map(|kb| crate::tui::keybinding::RegisteredKeybinding {
            key: kb.key.clone(),
            command: kb.command.clone(),
            arguments: kb.arguments.clone(),
        })
        .collect();
    // 初始化状态栏项
    for item in status_items {
        app.status_items.insert(item.id.clone(), item.text.clone());
    }
    app.status_text = format!("{} extension command(s) loaded", commands.len());
}

fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn ready_status(reason: &TurnEndReason) -> String {
    match reason {
        TurnEndReason::Completed { finish_reason } if finish_reason.as_str() == "stop" => {
            "Ready".into()
        },
        TurnEndReason::Completed { finish_reason } => {
            format!("Ready · {finish_reason}")
        },
        TurnEndReason::Failed { .. } => "Ready · error".into(),
        TurnEndReason::Cancelled { .. } => "Ready · aborted".into(),
        TurnEndReason::Interrupted { .. } => "Ready · interrupted".into(),
    }
}

/// Codex-style one-line tool call summary for the status bar.
#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use astrcode_core::{
        event::{
            DurableEvent, DurableEventPayload, EventPayload, LiveEvent, LiveEventPayload,
            StoredEvent,
        },
        tool::ToolResult,
    };
    use astrcode_protocol::{events::MessageDto, wire::MessageRoleDto};

    use super::*;
    use crate::tui::store::transcript::{MessageRole, ScrollbackEntry};

    fn make_app() -> App {
        App::new()
    }

    fn apply_payload(app: &mut App, payload: EventPayload) {
        let event = match payload {
            EventPayload::Durable(payload) => StoredEvent::new(
                1,
                DurableEvent::turn("session".into(), "turn".into(), payload),
            )
            .into(),
            EventPayload::Live(payload) => {
                LiveEvent::turn("session".into(), "turn".into(), payload).into()
            },
        };
        apply_event(app, &event);
    }

    fn tool_result(content: &str, is_error: bool) -> ToolResult {
        ToolResult {
            content: content.into(),
            is_error,
            error: None,
            metadata: BTreeMap::new(),
            duration_ms: None,
        }
    }

    #[test]
    fn first_line_preview_preserves_content_and_limits_characters() {
        for (text, max_chars, expected) in [
            ("hello", 10, "hello"),
            ("first\nsecond", 80, "first"),
            ("0123456789abcdef", 8, "01234567…"),
            ("你好世界abcd", 8, "你好世界abcd"),
            ("hello   world", 80, "hello   world"),
        ] {
            assert_eq!(truncate_first_line(text, max_chars), expected);
        }
    }

    #[test]
    fn assistant_deltas_enter_scrollback_incrementally() {
        let mut app = make_app();
        apply_payload(
            &mut app,
            EventPayload::Live(LiveEventPayload::AssistantMessageStarted {
                message_id: "msg-1".into(),
            }),
        );
        apply_payload(
            &mut app,
            EventPayload::Live(LiveEventPayload::AssistantMessageDelta {
                message_id: "msg-1".into(),
                delta: astrcode_core::event::AssistantDelta::Text("first line\nsecond".into()),
            }),
        );
        apply_payload(
            &mut app,
            EventPayload::Durable(DurableEventPayload::AssistantMessage {
                message_id: "msg-1".into(),
                text: "first line\nsecond".into(),
                reasoning_content: None,
                outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
            }),
        );
        assert_eq!(app.messages.len(), 1);
        assert_eq!(app.messages[0].body.plain_text(), "first line\nsecond");
        assert!(matches!(
            app.scrollback_queue.first(),
            Some(ScrollbackEntry::AssistantStreamHeader)
        ));
        assert!(
            app.scrollback_queue
                .last()
                .is_some_and(|e| matches!(e, ScrollbackEntry::BlankLine))
        );
        assert!(!app.scrollback_queue.iter().any(|e| {
            matches!(e, ScrollbackEntry::Message(m) if m.role == MessageRole::Assistant)
        }));
    }

    #[test]
    fn completion_statuses_preserve_actionable_reasons_without_scrollback() {
        let mut app = make_app();
        apply_payload(
            &mut app,
            EventPayload::Live(LiveEventPayload::AgentRunStarted),
        );
        assert!(app.is_streaming);
        assert_eq!(app.status_text, "Agent running");
        assert!(app.scrollback_queue.is_empty());

        apply_payload(
            &mut app,
            EventPayload::Live(LiveEventPayload::AgentRunEnded {
                reason: astrcode_core::event::TurnEndReason::Completed {
                    finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                },
            }),
        );
        assert!(!app.is_streaming);
        assert!(app.scrollback_queue.is_empty());
        assert_eq!(app.status_text, "Ready");

        apply_payload(
            &mut app,
            EventPayload::Durable(DurableEventPayload::TurnEnded {
                reason: astrcode_core::event::TurnEndReason::Completed {
                    finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                },
            }),
        );
        assert_eq!(app.status_text, "Ready");

        apply_payload(
            &mut app,
            EventPayload::Live(LiveEventPayload::AgentRunEnded {
                reason: astrcode_core::event::TurnEndReason::Cancelled {
                    reason: "turn aborted".into(),
                },
            }),
        );
        assert_eq!(app.status_text, "Ready · aborted");
    }

    #[test]
    fn input_history_recalls_prompts_and_commands() {
        let mut app = make_app();
        app.remember_input("first prompt");
        app.remember_input("/sessions");

        app.history_previous();
        assert_eq!(app.input_text(), "/sessions");
        assert!(app.show_slash_palette);

        app.history_previous();
        assert_eq!(app.input_text(), "first prompt");
        assert!(!app.show_slash_palette);

        app.history_next();
        assert_eq!(app.input_text(), "/sessions");

        app.history_next();
        assert!(app.input_text().is_empty());
    }

    #[test]
    fn resumed_snapshot_uses_explicit_compact_summary_semantics() {
        let mut app = make_app();
        let snapshot = SessionSnapshot {
            session_id: "session".into(),
            cursor: "1".into(),
            messages: vec![
                MessageDto {
                    role: MessageRoleDto::System,
                    content: "<compact_summary>legacy-looking text</compact_summary>".into(),
                    is_compact_summary: false,
                },
                MessageDto {
                    role: MessageRoleDto::System,
                    content: "summary without a marker".into(),
                    is_compact_summary: true,
                },
            ],
            model_id: "model".into(),
            working_dir: "/workspace".into(),
            agent_sessions: Vec::new(),
        };

        apply_session_resumed(&mut app, "session", &snapshot);

        assert_eq!(app.messages[0].label, "System");
        assert_eq!(app.messages[1].label, "Compacted");
    }

    #[test]
    fn tool_completion_uses_builtin_and_unknown_fallbacks() {
        let mut app = make_app();
        apply_payload(
            &mut app,
            EventPayload::Durable(DurableEventPayload::ToolCallRequested {
                provider_call_id: "provider-call".into(),
                arguments: "{}".into(),
                call_id: "call-1".into(),
                tool_name: "grep".into(),
            }),
        );
        apply_payload(
            &mut app,
            EventPayload::Durable(DurableEventPayload::ToolCallSettled {
                call_id: "call-1".into(),
                result: tool_result("match1\nmatch2\nmatch3", false),
                outcome: astrcode_core::event::ToolCallOutcome::Completed,
            }),
        );
        assert_eq!(app.messages.len(), 1);
        assert!(app.messages[0].body.plain_text().contains("● 3 match"));

        apply_payload(
            &mut app,
            EventPayload::Durable(DurableEventPayload::ToolCallSettled {
                call_id: "call-extension".into(),
                result: tool_result("plain extension output", false),
                outcome: astrcode_core::event::ToolCallOutcome::Completed,
            }),
        );
        assert_eq!(app.messages.len(), 2);
        assert!(
            app.messages[1]
                .body
                .plain_text()
                .contains("plain extension output")
        );
    }

    #[test]
    fn tool_error_shows_in_transcript() {
        let mut app = make_app();
        apply_payload(
            &mut app,
            EventPayload::Durable(DurableEventPayload::ToolCallRequested {
                provider_call_id: "provider-call".into(),
                arguments: "{}".into(),
                call_id: "call-1".into(),
                tool_name: "shell".into(),
            }),
        );
        apply_payload(
            &mut app,
            EventPayload::Durable(DurableEventPayload::ToolCallSettled {
                call_id: "call-1".into(),
                result: tool_result("permission denied", true),
                outcome: astrcode_core::event::ToolCallOutcome::Completed,
            }),
        );
        assert_eq!(app.messages.len(), 1);
        assert_eq!(app.messages[0].role, MessageRole::Error);
        assert!(app.messages[0].body.plain_text().contains("✗"));
    }

    #[test]
    fn tool_execution_terminal_states_are_distinct() {
        let cases = [
            (
                EventPayload::Durable(DurableEventPayload::ToolCallSettled {
                    call_id: "failed".into(),
                    outcome: astrcode_core::event::ToolCallOutcome::Failed,
                    result: astrcode_core::tool::ToolResult::error("process spawn failed")
                        .with_metadata(Default::default())
                        .with_duration_ms(None),
                }),
                MessageRole::Error,
                "Execution failed",
            ),
            (
                EventPayload::Durable(DurableEventPayload::ToolCallSettled {
                    call_id: "cancelled".into(),
                    outcome: astrcode_core::event::ToolCallOutcome::Cancelled,
                    result: astrcode_core::tool::ToolResult::error(format!(
                        "Tool cancelled: {}",
                        "turn aborted".to_owned()
                    ))
                    .with_duration_ms(None),
                }),
                MessageRole::Tool,
                "Cancelled",
            ),
        ];

        for (payload, expected_role, expected_text) in cases {
            let mut app = make_app();
            apply_payload(&mut app, payload);
            assert_eq!(app.messages.len(), 1);
            assert_eq!(app.messages[0].role, expected_role);
            assert!(app.messages[0].body.plain_text().contains(expected_text));
        }
    }

    #[test]
    fn tool_output_delta_only_updates_status() {
        let mut app = make_app();
        apply_payload(
            &mut app,
            EventPayload::Live(LiveEventPayload::ToolCallPreviewStarted {
                message_id: "message".into(),
                call_id: "call-1".into(),
                tool_name: "shell".into(),
            }),
        );
        app.scrollback_queue.clear();
        apply_payload(
            &mut app,
            EventPayload::Live(LiveEventPayload::ToolOutputDelta {
                call_id: "call-1".into(),
                stream: astrcode_core::event::ToolOutputStream::Stdout,
                delta: "lots of output\n".into(),
            }),
        );
        assert!(app.scrollback_queue.is_empty());
        assert!(app.status_text.contains("Receiving"));
    }

    #[test]
    fn agent_tool_shows_compact_task_summary() {
        let mut app = make_app();
        apply_payload(
            &mut app,
            EventPayload::Durable(DurableEventPayload::ToolCallRequested {
                provider_call_id: "provider-call".into(),
                arguments: "{}".into(),
                call_id: "call-agent".into(),
                tool_name: "agent".into(),
            }),
        );
        apply_payload(
            &mut app,
            EventPayload::Durable(DurableEventPayload::ToolCallSettled {
                call_id: "call-agent".into(),
                result: tool_result("Found 3 relevant files", false),
                outcome: astrcode_core::event::ToolCallOutcome::Completed,
            }),
        );
        assert_eq!(app.messages.len(), 1);
        assert!(
            app.messages[0]
                .body
                .plain_text()
                .contains("● Task completed")
        );
    }

    #[test]
    fn child_session_started_does_not_hijack_active_session() {
        use astrcode_core::{
            event::{ParentSessionRef, PersistedSystemPrompt, SessionStarted, SystemPromptSource},
            tool::SessionToolSelection,
        };

        let session_started = |parent: Option<ParentSessionRef>, working_dir: &str| {
            DurableEventPayload::SessionStarted(SessionStarted {
                working_dir: working_dir.into(),
                model_id: "model-main".into(),
                model_override: None,
                parent,
                tool_selection: SessionToolSelection::default(),
                source_extension: None,
                initial_system_prompt: PersistedSystemPrompt {
                    text: "system".into(),
                    fingerprint: "fp".into(),
                    extra_system_prompt: None,
                    source: SystemPromptSource::Native,
                },
            })
        };

        let mut app = make_app();
        let orphan_child: Event = StoredEvent::new(
            0,
            DurableEvent::session(
                "child-before-root".into(),
                session_started(
                    Some(ParentSessionRef {
                        session_id: "root-session".into(),
                    }),
                    "/child",
                ),
            ),
        )
        .into();
        apply_event(&mut app, &orphan_child);
        assert!(app.active_session_id.is_none());

        let root_started: Event = StoredEvent::new(
            0,
            DurableEvent::session("root-session".into(), session_started(None, "/root")),
        )
        .into();
        apply_event(&mut app, &root_started);
        assert_eq!(app.active_session_id.as_deref(), Some("root-session"));
        assert_eq!(app.working_dir, "/root");

        let child_started: Event = StoredEvent::new(
            0,
            DurableEvent::session(
                "child-session".into(),
                session_started(
                    Some(ParentSessionRef {
                        session_id: "root-session".into(),
                    }),
                    "/child",
                ),
            ),
        )
        .into();
        apply_event(&mut app, &child_started);
        assert_eq!(app.active_session_id.as_deref(), Some("root-session"));
        assert_eq!(app.working_dir, "/root");
        assert_eq!(app.messages.len(), 1);
    }

    #[test]
    fn compaction_ended_skipped_and_failed_clear_compacting_state() {
        let mut app = make_app();
        apply_payload(
            &mut app,
            EventPayload::Live(LiveEventPayload::CompactionStarted),
        );
        assert!(app.is_compacting);
        assert_eq!(app.messages.len(), 1);
        assert_eq!(app.messages[0].key.as_deref(), Some("compaction"));

        apply_payload(
            &mut app,
            EventPayload::Live(LiveEventPayload::CompactionEnded {
                outcome: CompactionOutcome::Skipped {
                    reason: "nothing to compact".into(),
                },
            }),
        );
        assert!(!app.is_compacting);
        assert!(app.messages.is_empty());
        assert!(app.status_text.contains("Compaction skipped"));

        apply_payload(
            &mut app,
            EventPayload::Live(LiveEventPayload::CompactionStarted),
        );
        assert!(app.is_compacting);
        apply_payload(
            &mut app,
            EventPayload::Live(LiveEventPayload::CompactionEnded {
                outcome: CompactionOutcome::Failed {
                    reason: "provider timeout".into(),
                },
            }),
        );
        assert!(!app.is_compacting);
        assert_eq!(app.messages.len(), 1);
        assert_eq!(app.messages[0].role, MessageRole::Error);
        assert_eq!(app.messages[0].key, None);
        let body = app.messages[0].body.plain_text();
        assert!(body.contains("Compaction failed: provider timeout"));
        assert_eq!(app.status_text, "Ready · compaction failed");
    }
}
