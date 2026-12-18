//! 从 durable projection 派生运行时 context。

use std::sync::Arc;

use astrcode_context::{ContextSnapshot, token_estimate::estimate_tool_definition_tokens};
use astrcode_core::{llm::SharedTranscriptMessage, tool::ToolDefinition};
use astrcode_session_projection::SessionReadModel;

/// 构造完整带 durable 元数据（`message_id`/`origin`）的快照，供需要保留尾部元数据的
/// compaction 持久化路径使用。
pub(crate) fn context_snapshot(model: &SessionReadModel) -> ContextSnapshot {
    let transcript: Vec<_> = model
        .model_context
        .messages
        .iter()
        .map(|entry| SharedTranscriptMessage {
            message: Arc::clone(&entry.message),
            message_id: entry.message_id.clone(),
            origin: entry.origin,
        })
        .collect();
    let transcript_len = transcript.len();
    let usage = model.model_context.usage.as_ref();
    let (snapshot, covered_message_count) = match usage {
        Some(usage) if usage.covered_message_count < transcript_len => {
            let (snapshot, covered) = ContextSnapshot::from_shared_transcript_with_prefix(
                model.stats.last_seq,
                model.system_prompt.text.clone(),
                transcript,
                usage.covered_message_count,
            );
            (snapshot, Some(covered))
        },
        _ => {
            let snapshot = ContextSnapshot::from_shared_transcript(
                model.stats.last_seq,
                model.system_prompt.text.clone(),
                transcript,
            );
            let covered = usage
                .is_some_and(|usage| usage.covered_message_count == transcript_len)
                .then_some(snapshot.messages().len());
            (snapshot, covered)
        },
    };
    attach_usage_anchor(snapshot, model, covered_message_count, &[])
}

/// 构造运行时 provider context 快照，并在刚激活新 deferred 工具的过渡步将未锚定工具定义
/// 估算直接折算进 `usage` 锚点，避免单步批量激活时低估输入 token。
///
/// 请求准备阶段不回写 durable 尾部元数据，因此跳过每条消息的 `message_id` 字符串克隆。
pub(crate) fn context_snapshot_for_tools(
    model: &SessionReadModel,
    visible_tools: &[ToolDefinition],
) -> ContextSnapshot {
    let messages: Vec<_> = model
        .model_context
        .messages
        .iter()
        .map(|entry| Arc::clone(&entry.message))
        .collect();
    let transcript_len = messages.len();
    let usage = model.model_context.usage.as_ref();
    let (snapshot, covered_message_count) = match usage {
        Some(usage) if usage.covered_message_count < transcript_len => {
            let (snapshot, covered) = ContextSnapshot::from_shared_messages_with_prefix(
                model.stats.last_seq,
                model.system_prompt.text.clone(),
                messages,
                usage.covered_message_count,
            );
            (snapshot, Some(covered))
        },
        _ => {
            let snapshot = ContextSnapshot::from_shared_messages(
                model.stats.last_seq,
                model.system_prompt.text.clone(),
                messages,
            );
            let covered = usage
                .is_some_and(|usage| usage.covered_message_count == transcript_len)
                .then_some(snapshot.messages().len());
            (snapshot, covered)
        },
    };
    attach_usage_anchor(snapshot, model, covered_message_count, visible_tools)
}

fn attach_usage_anchor(
    snapshot: ContextSnapshot,
    model: &SessionReadModel,
    covered_message_count: Option<usize>,
    visible_tools: &[ToolDefinition],
) -> ContextSnapshot {
    let (Some(usage), Some(covered_message_count)) =
        (model.model_context.usage.as_ref(), covered_message_count)
    else {
        return snapshot;
    };
    let unanchored_names = model
        .model_context
        .activated_deferred_tools
        .get(model.model_context.usage_deferred_tool_count..)
        .unwrap_or(&[]);
    let unanchored_tools_tokens = if unanchored_names.is_empty() || visible_tools.is_empty() {
        0
    } else {
        let unanchored_defs: Vec<&ToolDefinition> = visible_tools
            .iter()
            .filter(|tool| unanchored_names.iter().any(|name| name == &tool.name))
            .collect();
        estimate_tool_definition_tokens(&unanchored_defs)
    };
    snapshot.with_input_token_anchor(
        usage.context_tokens.saturating_add(unanchored_tools_tokens),
        usage.model_context_window,
        covered_message_count,
    )
}

#[cfg(test)]
mod tests {
    use astrcode_core::{
        event::ContextTokenAnchor,
        llm::{LlmContent, LlmMessage, LlmRole, TranscriptMessageOrigin},
        types::new_session_id,
    };
    use astrcode_session_projection::{SequencedLlmMessage, SessionReadModel};

    use super::*;
    use crate::test_support::read_model;

    fn sample_model() -> SessionReadModel {
        let mut model = read_model(new_session_id());
        model.model_context.messages.push(SequencedLlmMessage {
            message: Arc::new(LlmMessage::user("hello")),
            message_id: None,
            updated_seq: 1,
            origin: Some(TranscriptMessageOrigin::TurnAborted),
        });
        model.model_context.messages.push(SequencedLlmMessage {
            message: Arc::new(LlmMessage::system("stale system in store")),
            message_id: None,
            updated_seq: 2,
            origin: None,
        });
        model.model_context.messages.push(SequencedLlmMessage {
            message: Arc::new(LlmMessage::assistant("ctx")),
            message_id: None,
            updated_seq: 3,
            origin: None,
        });
        model
    }

    #[test]
    fn context_snapshot_excludes_system_and_includes_transcript() {
        let model = sample_model();
        let snapshot = context_snapshot(&model);
        assert_eq!(snapshot.messages().len(), 2);
        assert!(
            snapshot
                .messages()
                .iter()
                .all(|message| message.role != LlmRole::System)
        );
        let owned_messages = snapshot
            .messages()
            .iter()
            .map(|message| (**message).clone())
            .collect::<Vec<_>>();
        assert_eq!(
            snapshot
                .retained_transcript_messages(&owned_messages)
                .unwrap()[0]
                .origin,
            Some(TranscriptMessageOrigin::TurnAborted)
        );
    }

    #[test]
    fn context_snapshot_builds_request_with_its_system_prompt() {
        let mut model = sample_model();
        Arc::make_mut(&mut model.system_prompt).text = "fresh system".into();
        let snapshot = context_snapshot(&model);
        let messages = snapshot.own_request_messages();
        assert!(messages.iter().any(|m| {
            m.role == LlmRole::System
                && m.content.iter().any(|c| {
                    matches!(
                        c,
                        LlmContent::Text { text } if text.contains("fresh")
                    )
                })
        }));
        assert!(!messages.iter().any(|m| {
            m.role == LlmRole::System
                && m.content.iter().any(|c| {
                    matches!(
                        c,
                        LlmContent::Text { text } if text == "stale system in store"
                    )
                })
        }));
    }

    #[test]
    fn usage_anchor_follows_the_normalized_transcript_prefix() {
        for invisible in [LlmMessage::system("stale"), LlmMessage::assistant("")] {
            let mut model = sample_model();
            model.model_context.messages[1].message = Arc::new(invisible);
            model.model_context.usage = Some(ContextTokenAnchor {
                context_tokens: 180_000,
                model_context_window: 200_000,
                covered_message_count: 3,
            });
            let covered = context_snapshot(&model);
            assert_eq!(covered.estimate_own_input_tokens(0, 200_000), 180_000);
            assert_eq!(covered.estimate_own_input_tokens(4_500, 200_000), 180_000);
            model.model_context.messages.push(SequencedLlmMessage {
                message: Arc::new(LlmMessage::user("tail ".repeat(400))),
                message_id: None,
                updated_seq: 4,
                origin: None,
            });
            let with_tail = context_snapshot(&model);
            assert!(with_tail.estimate_own_input_tokens(0, 200_000) > 180_400);
        }

        // 刚激活未锚定 deferred 工具仅叠加新增工具增量，下一步重新锚定后归零。
        let mut model = sample_model();
        model.model_context.usage = Some(ContextTokenAnchor {
            context_tokens: 180_000,
            model_context_window: 200_000,
            covered_message_count: 3,
        });
        model.model_context.activated_deferred_tools = vec!["mcp__old".into(), "mcp__new".into()];
        model.model_context.usage_deferred_tool_count = 1;
        let tool = |name: &str, desc: &str| ToolDefinition {
            name: name.into(),
            description: desc.into(),
            parameters: serde_json::json!({"type": "object"}),
            strict: false,
            origin: astrcode_core::tool::ToolOrigin::Bundled,
        };
        let visible = [
            tool("mcp__old", "old"),
            tool("mcp__new", &"new ".repeat(40)),
        ];
        let new_tokens = estimate_tool_definition_tokens(&[&visible[1]]);
        let all_tokens = estimate_tool_definition_tokens(&visible);
        assert_eq!(
            context_snapshot_for_tools(&model, &visible)
                .estimate_own_input_tokens(all_tokens, 200_000),
            180_000 + new_tokens
        );
        model.model_context.usage_deferred_tool_count = 2;
        assert_eq!(
            context_snapshot_for_tools(&model, &visible)
                .estimate_own_input_tokens(all_tokens, 200_000),
            180_000
        );
    }
}
