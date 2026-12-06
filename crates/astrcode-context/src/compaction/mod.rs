//! LLM 驱动的上下文压缩模块。
//!
//! 当上下文窗口接近容量上限时，通过 LLM 对历史对话进行摘要压缩，
//! 保留关键信息的同时释放 token 空间。
//!
//! 这里定义 compact 的语义边界：如何选择要压缩的消息、如何渲染摘要
//! request、如何校验模型返回的 `<summary>`，以及如何把摘要重新组装成
//! provider 可见的 synthetic user message。真正的工具权限、hook 和 provider
//! 调用细节由调用方通过闭包承担。

use std::{borrow::Borrow, future::Future};

use astrcode_core::llm::{LlmContent, LlmError, LlmMessage, LlmRole};

use crate::ContextSettings;

const COMPACT_SUMMARY_END: &str = "</compact_summary>";
const MAX_PTL_RETRIES: usize = 3;
const MAX_SUMMARY_LINE_CHARS: usize = 320;
/// 单轮长程自主执行（<=1 条非合成 user 消息）触发步级切分时，默认原文保留的最近 assistant step 数。
const DEFAULT_SINGLE_TURN_KEEP_RECENT_STEPS: usize = 2;

mod assemble;
mod parse;
mod plan;
mod post_compact;
mod prompt;
pub mod prune;

use parse::{CompactParseError, parse_compact_output};
use plan::{CompactPromptMode, PreparedCompactInput, visible_message_text};
pub use post_compact::append_compact_retained_context;
pub use prune::{
    MICRO_COMPACT_MIN_SAVINGS_CHARS, MICRO_COMPACT_TRIGGER_RATIO, ToolResultPrunePolicy,
    ToolResultPruneReport, micro_compact_cutoff, prune_tool_results_before,
};

use crate::{
    CompactError, CompactResult, CompactSkipReason, CompactSummaryRenderOptions,
    is_prompt_too_long_message, is_synthetic_context_message,
};

/// 一次 LLM compact 摘要请求的消息序列与缓存前缀边界。
#[derive(Debug, Clone)]
pub struct CompactLlmRequest {
    pub messages: Vec<LlmMessage>,
    /// `messages` 中与主对话共享 KV cache 的稳定前缀长度（不含尾部一次性 compact 指令）。
    /// 当 PTL 降级到归一化/裁剪路径时为 `None`。
    pub durable_prefix_len: Option<usize>,
}

pub struct CompactExecution {
    pub result: CompactResult,
    pub llm_attempt: LlmCompactAttempt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmCompactAttempt {
    NotAttempted,
    Succeeded,
    Failed,
}

struct PreparedCompactParts {
    prefix: Vec<LlmMessage>,
    retained_messages: Vec<LlmMessage>,
    pre_tokens: usize,
    messages_removed: usize,
}

impl From<CompactParseError> for CompactError {
    fn from(value: CompactParseError) -> Self {
        Self::Parse(value.to_string())
    }
}

fn compact_messages_with_render_options_and_keep(
    messages: &[LlmMessage],
    system_prompt: Option<&str>,
    render_options: &CompactSummaryRenderOptions,
    keep_recent_turns: Option<usize>,
) -> Result<CompactResult, CompactSkipReason> {
    let parts = prepare_compact_parts(messages, system_prompt, keep_recent_turns)?;
    let summary = summarize_prefix(&parts.prefix);
    Ok(finish_compact_summary(
        summary,
        parts.retained_messages,
        parts.pre_tokens,
        parts.messages_removed,
        system_prompt,
        render_options,
    ))
}

/// 使用调用方提供的文本请求函数生成 compact summary。
///
/// 主路径（forked cache-sharing）原样保留主对话前缀消息，使 provider KV cache 直接命中；
/// 仅在触发上下文窗口溢出（PTL）时降级到归一化转录并逐轮裁剪最早历史。
async fn compact_messages_with_request<F, Fut>(
    messages: &[LlmMessage],
    system_prompt: Option<&str>,
    settings: &ContextSettings,
    render_options: &CompactSummaryRenderOptions,
    keep_recent_turns: Option<usize>,
    mut request_text: F,
) -> Result<CompactResult, CompactError>
where
    F: FnMut(CompactLlmRequest) -> Fut,
    Fut: Future<Output = Result<String, CompactError>>,
{
    let parts = prepare_compact_parts(messages, system_prompt, keep_recent_turns)?;
    let primary_mode = if plan::has_previous_summary(&parts.prefix) {
        CompactPromptMode::IncrementalInTranscript
    } else {
        CompactPromptMode::Fresh
    };
    let mut repair_feedback: Option<String> = None;
    let mut fallback_state: Option<(PreparedCompactInput, Vec<usize>)> = None;
    let mut ptl_retries = 0usize;
    let mut ptl_rounds_dropped = 0usize;
    let mut repair_attempts = 0u8;
    let max_attempts = settings.compact_max_retry_attempts.max(1);
    let mut last_error: Option<CompactError> = None;

    while repair_attempts < max_attempts {
        let compact_request = match &fallback_state {
            None => build_compact_request(
                &parts.prefix,
                &primary_mode,
                true,
                system_prompt,
                settings,
                repair_feedback.as_deref(),
                &render_options.custom_instructions,
            ),
            Some((prepared_input, round_starts)) => {
                let Some(message_start) = round_starts.get(ptl_rounds_dropped).copied() else {
                    break;
                };
                build_compact_request(
                    &prepared_input.messages[message_start..],
                    &prepared_input.prompt_mode,
                    false,
                    system_prompt,
                    settings,
                    repair_feedback.as_deref(),
                    &render_options.custom_instructions,
                )
            },
        };
        let output = match request_text(compact_request).await {
            Ok(output) => output,
            Err(error) if should_retry_prompt_too_long(&error) => {
                if fallback_state.is_none() {
                    let prepared_input = plan::prepare_compact_input(&parts.prefix);
                    let round_starts = api_round_starts(&prepared_input.messages);
                    ptl_retries = 1;
                    ptl_rounds_dropped = usize::from(round_starts.len() > 1);
                    if ptl_rounds_dropped >= round_starts.len() {
                        last_error = Some(error);
                        break;
                    }
                    fallback_state = Some((prepared_input, round_starts));
                    continue;
                }
                let round_count = fallback_state
                    .as_ref()
                    .map_or(0, |(_, starts)| starts.len());
                let next_retry = ptl_retries + 1;
                let next_drop = next_ptl_round_drop(ptl_rounds_dropped, round_count, next_retry);
                if next_retry > MAX_PTL_RETRIES || next_drop >= round_count {
                    last_error = Some(error);
                    break;
                }
                ptl_retries = next_retry;
                ptl_rounds_dropped = next_drop;
                continue;
            },
            Err(error) => {
                last_error = Some(error);
                break;
            },
        };
        repair_attempts += 1;
        match parse_compact_output(&output) {
            Ok(parsed) => {
                return Ok(finish_compact_summary(
                    assemble::sanitize_compact_summary(&parsed.summary),
                    parts.retained_messages,
                    parts.pre_tokens,
                    parts.messages_removed,
                    system_prompt,
                    render_options,
                ));
            },
            Err(error) => {
                repair_feedback = Some(error.to_string());
                last_error = Some(error.into());
            },
        }
    }

    Err(last_error.unwrap_or_else(|| {
        CompactParseError::new("compact response did not contain a summary").into()
    }))
}

/// LLM compact + deterministic fallback 的统一入口。
///
/// 先尝试调用 LLM 生成摘要，失败时降级到确定性模板。
/// 用于 auto-compact 和 manual compact 两条路径。
pub async fn compact_messages_with_fallback<F, Fut>(
    messages: &[LlmMessage],
    system_prompt: Option<&str>,
    settings: &ContextSettings,
    render_options: &CompactSummaryRenderOptions,
    keep_recent_turns: Option<usize>,
    request_text: F,
) -> Result<CompactExecution, CompactSkipReason>
where
    F: FnMut(CompactLlmRequest) -> Fut,
    Fut: Future<Output = Result<String, CompactError>>,
{
    match compact_messages_with_request(
        messages,
        system_prompt,
        settings,
        render_options,
        keep_recent_turns,
        request_text,
    )
    .await
    {
        Ok(result) => Ok(CompactExecution {
            result,
            llm_attempt: LlmCompactAttempt::Succeeded,
        }),
        Err(CompactError::Skip(reason)) => Err(reason),
        Err(error) => {
            tracing::warn!(%error, "LLM compact failed, falling back to deterministic");
            compact_messages_with_render_options_and_keep(
                messages,
                system_prompt,
                render_options,
                keep_recent_turns,
            )
            .map(|result| CompactExecution {
                result,
                llm_attempt: LlmCompactAttempt::Failed,
            })
        },
    }
}

/// 仅使用确定性模板压缩，不调用 LLM。
pub fn compact_messages_deterministic(
    messages: &[LlmMessage],
    system_prompt: Option<&str>,
    render_options: &CompactSummaryRenderOptions,
    keep_recent_turns: Option<usize>,
) -> Result<CompactExecution, CompactSkipReason> {
    compact_messages_with_render_options_and_keep(
        messages,
        system_prompt,
        render_options,
        keep_recent_turns,
    )
    .map(|result| CompactExecution {
        result,
        llm_attempt: LlmCompactAttempt::NotAttempted,
    })
}

/// 零分配判断当前历史是否存在可安全压缩的前缀。
///
/// 与 `prepare_compact_parts` 共享完全相同的切分边界，供 auto-compact 门控和
/// `CompactionPipeline` 在发起 provider `count_tokens` 或落盘快照前快速剪枝。
pub fn can_compact_messages<M: Borrow<LlmMessage>>(
    messages: &[M],
    keep_recent_turns: Option<usize>,
) -> bool {
    !messages.is_empty() && split_compact_start(messages, keep_recent_turns).is_some()
}

fn next_ptl_round_drop(current_dropped: usize, round_count: usize, next_retry: usize) -> usize {
    let target = match next_retry {
        2 => round_count / 3,
        3 => (round_count.saturating_mul(2)) / 3,
        _ => current_dropped.saturating_add(1),
    };
    target.max(current_dropped.saturating_add(1))
}

fn should_retry_prompt_too_long(error: &CompactError) -> bool {
    matches!(
        error,
        CompactError::Llm(LlmError::ContextWindowExceeded { .. })
    ) || is_prompt_too_long_message(&error.to_string())
}

/// 是否可在 `split_after` 所指的 message 之后切分压缩边界（Kimi `canSplitAfter` 语义）。
///
/// `keep_start` 为保留区首条消息下标时，应对 `split_after = keep_start - 1` 调用本函数。
fn can_split_after<M: Borrow<LlmMessage>>(messages: &[M], split_after: usize) -> bool {
    let Some(message) = messages.get(split_after).map(Borrow::borrow) else {
        return true;
    };
    if message.role == LlmRole::User && !is_synthetic_context_message(message) {
        return false;
    }
    if message.role == LlmRole::Assistant {
        let has_tool_calls = message
            .content
            .iter()
            .any(|content| matches!(content, LlmContent::ToolCall { .. }));
        if has_tool_calls {
            return false;
        }
    }
    if messages
        .get(split_after + 1)
        .is_some_and(|next| next.borrow().role == LlmRole::Tool)
    {
        return false;
    }
    true
}

fn can_compact_before<M: Borrow<LlmMessage>>(messages: &[M], keep_start: usize) -> bool {
    if keep_start == 0 {
        return false;
    }
    can_split_after(messages, keep_start - 1)
}

fn adjust_keep_start_to_safe_boundary<M: Borrow<LlmMessage>>(
    messages: &[M],
    turn_starts: &[usize],
    mut keep_start: usize,
) -> Option<usize> {
    while keep_start > 0 && !can_compact_before(messages, keep_start) {
        let previous = turn_starts
            .iter()
            .rev()
            .copied()
            .find(|index| *index < keep_start)?;
        keep_start = previous;
    }
    can_compact_before(messages, keep_start).then_some(keep_start)
}

fn split_compact_start<M: Borrow<LlmMessage>>(
    messages: &[M],
    keep_recent_turns: Option<usize>,
) -> Option<usize> {
    let has_assistant = messages.iter().any(|message| {
        let message = message.borrow();
        message.role == LlmRole::Assistant && !is_synthetic_context_message(message)
    });
    if !has_assistant {
        return None;
    }

    // 将 `keep_recent_turns` 兜底为 1，多轮对话默认保留最近一轮 user turn。
    let keep_turns = keep_recent_turns.unwrap_or(1);
    if keep_turns == 0 {
        return plan::has_compressible_messages(messages).then_some(messages.len());
    }

    let turn_starts = user_turn_starts(messages);
    if turn_starts.len() > keep_turns {
        let candidate = turn_starts
            .get(turn_starts.len().saturating_sub(keep_turns))
            .copied()?;
        let keep_start = adjust_keep_start_to_safe_boundary(messages, &turn_starts, candidate)?;
        return plan::has_compressible_messages(&messages[..keep_start]).then_some(keep_start);
    }

    // 单轮长程自主执行或上一轮 compact 后（非合成 user turn <= 1）：
    // 按安全的 assistant-step 边界切分，保留最近若干完整工具轮次，避免单轮永不压缩死锁。
    if turn_starts.len() <= 1 {
        let step_starts = single_turn_step_starts(messages);
        if !step_starts.is_empty() {
            let keep_start = step_starts[step_starts
                .len()
                .saturating_sub(DEFAULT_SINGLE_TURN_KEEP_RECENT_STEPS)];
            return Some(keep_start);
        }
    }

    None
}

fn single_turn_step_starts<M: Borrow<LlmMessage>>(messages: &[M]) -> Vec<usize> {
    (1..messages.len())
        .filter(|&index| {
            messages[index].borrow().role == LlmRole::Assistant
                && can_compact_before(messages, index)
                && plan::has_compressible_messages(&messages[..index])
        })
        .collect()
}

fn removed_visible_messages(messages: &[LlmMessage]) -> usize {
    messages
        .iter()
        .filter(|message| !is_synthetic_context_message(message))
        .count()
}

fn prepare_compact_parts(
    messages: &[LlmMessage],
    system_prompt: Option<&str>,
    keep_recent_turns: Option<usize>,
) -> Result<PreparedCompactParts, CompactSkipReason> {
    if messages.is_empty() {
        return Err(CompactSkipReason::Empty);
    }
    let keep_start = split_compact_start(messages, keep_recent_turns)
        .ok_or(CompactSkipReason::NothingToCompact)?;

    let prefix = messages[..keep_start].to_vec();
    let retained_messages = messages[keep_start..].to_vec();
    let pre_tokens =
        crate::token_budget::estimate_request_tokens_with_prompt(messages, system_prompt);
    let messages_removed = removed_visible_messages(&prefix);
    Ok(PreparedCompactParts {
        prefix,
        retained_messages,
        pre_tokens,
        messages_removed,
    })
}

fn user_turn_starts<M: Borrow<LlmMessage>>(messages: &[M]) -> Vec<usize> {
    messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            let message = message.borrow();
            (message.role == LlmRole::User && !is_synthetic_context_message(message))
                .then_some(index)
        })
        .collect()
}

fn build_compact_request(
    history: &[LlmMessage],
    mode: &CompactPromptMode,
    share_prefix_cache: bool,
    system_prompt: Option<&str>,
    settings: &ContextSettings,
    repair_feedback: Option<&str>,
    custom_instructions: &[String],
) -> CompactLlmRequest {
    let mut messages = Vec::with_capacity(history.len() + 3);
    if let Some(system_prompt) = system_prompt {
        messages.extend(crate::prompt_engine::system_messages_from_prompt(
            system_prompt,
        ));
    }
    messages.extend_from_slice(history);
    let durable_prefix_len = share_prefix_cache.then_some(messages.len());
    messages.push(LlmMessage::user(prompt::render_compact_request(
        mode,
        settings,
        repair_feedback,
        custom_instructions,
    )));
    CompactLlmRequest {
        messages,
        durable_prefix_len,
    }
}

fn api_round_starts(messages: &[LlmMessage]) -> Vec<usize> {
    if messages.is_empty() {
        return Vec::new();
    }
    std::iter::once(0)
        .chain(
            messages
                .iter()
                .enumerate()
                .skip(1)
                .filter_map(|(index, message)| (message.role == LlmRole::User).then_some(index)),
        )
        .collect()
}

fn finish_compact_summary(
    summary: String,
    retained_messages: Vec<LlmMessage>,
    pre_tokens: usize,
    messages_removed: usize,
    system_prompt: Option<&str>,
    render_options: &CompactSummaryRenderOptions,
) -> CompactResult {
    let summary_messages = vec![LlmMessage::user(assemble::compact_summary_message_text(
        &summary,
        render_options,
    ))];
    let post_tokens = crate::token_budget::estimate_request_tokens_with_prompt(
        summary_messages.iter().chain(&retained_messages),
        system_prompt,
    );

    CompactResult {
        pre_tokens,
        post_tokens,
        summary,
        messages_removed,
        summary_messages,
        retained_messages,
        transcript_path: render_options.transcript_path.clone(),
    }
}

fn summarize_prefix(messages: &[LlmMessage]) -> String {
    let mut lines = vec![
        "1. Primary Request and Intent:".to_string(),
        format!("   - Compacted {} earlier messages.", messages.len()),
        String::new(),
        "2. Key Technical Concepts:".to_string(),
        "   - (unknown from deterministic fallback)".to_string(),
        String::new(),
        "3. Files and Code Sections:".to_string(),
        "   - (none)".to_string(),
        String::new(),
        "4. Errors and fixes:".to_string(),
        "   - (none)".to_string(),
        String::new(),
        "5. Problem Solving:".to_string(),
        "   - Deterministic fallback summary was used because provider-backed compact was \
         unavailable."
            .to_string(),
        String::new(),
        "6. All user messages:".to_string(),
    ];

    let recent_start = messages.len().saturating_sub(12);
    // 单轮长程任务的前缀超过 12 条消息时，务必保留首条真实用户请求，避免降级摘要丢失主目标。
    if let Some((first_user_idx, first_user)) = messages.iter().enumerate().find(|(_, message)| {
        message.role == LlmRole::User && !is_synthetic_context_message(message)
    }) && first_user_idx < recent_start
    {
        let text = visible_message_text(first_user);
        if !text.trim().is_empty() {
            lines.push(format!("   - {}", summary_line(&text)));
        }
    }

    for message in &messages[recent_start..] {
        let role = message.role.as_str();
        let text = visible_message_text(message);
        if text.trim().is_empty() {
            continue;
        }
        let text = summary_line(&text);
        if message.role == LlmRole::User {
            lines.push(format!("   - {text}"));
        } else {
            lines.push(format!("   - {role}: {text}"));
        }
    }
    lines.extend([
        String::new(),
        "7. Pending Tasks:".to_string(),
        "   - (unknown)".to_string(),
        String::new(),
        "8. Current Work:".to_string(),
        "   - (unknown)".to_string(),
        String::new(),
        "9. Optional Next Step:".to_string(),
        "   - (none)".to_string(),
    ]);

    lines.join("\n")
}

fn summary_line(text: &str) -> String {
    let mut line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((byte_index, _)) = line.char_indices().nth(MAX_SUMMARY_LINE_CHARS) {
        line.truncate(byte_index);
        line.push('…');
    }
    line
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;

    fn assistant_tool_call(call_id: &str, name: &str, arguments: serde_json::Value) -> LlmMessage {
        LlmMessage {
            role: LlmRole::Assistant,
            content: vec![LlmContent::ToolCall {
                provider_call_id: None,
                call_id: call_id.into(),
                name: name.into(),
                arguments,
                raw_arguments: None,
            }],
            name: None,
            reasoning_content: None,
        }
    }

    fn valid_compact_summary() -> &'static str {
        r#"<analysis>
The summary should preserve the compact contract and omit this scratchpad later.
</analysis>

<summary>
1. Primary Request and Intent:
   preserve structure

2. Key Technical Concepts:
   - compact

3. Files and Code Sections:
   - crates/astrcode-context/src/compaction/mod.rs

4. Errors and fixes:
   - (none)

5. Problem Solving:
   compacted

6. All user messages:
   - user asked for compact

7. Pending Tasks:
   - (none)

8. Current Work:
   compact parser

9. Optional Next Step:
   - (none)
</summary>"#
    }

    #[test]
    fn summary_formatting_and_message_round_trip_strip_scratchpad_markup() {
        let formatted = assemble::format_compact_summary(
            r#"
<analysis>
scratchpad that should not survive
</analysis>

<summary>
1. Primary Request and Intent:
   migrate context-window
</summary>
"#,
        );
        assert_eq!(
            formatted,
            "Summary:\n1. Primary Request and Intent:\n   migrate context-window"
        );
        assert!(!formatted.contains("<analysis>"));
        assert!(!formatted.contains("<summary>"));

        let message = assemble::compact_summary_message_text(
            "1. Primary Request and Intent:\n   keep user intent",
            &CompactSummaryRenderOptions {
                transcript_path: Some(r"C:\workspace\.astrcode\compact.jsonl".into()),
                custom_instructions: Vec::new(),
            },
        );
        assert!(message.starts_with("<compact_summary>\nThis session is being continued"));
        assert!(message.contains("Resume directly: do not acknowledge this summary"));
        assert!(
            message.contains(r"read the full transcript at C:\workspace\.astrcode\compact.jsonl")
        );
        assert_eq!(
            assemble::parse_compact_summary_message(&message)
                .unwrap()
                .summary,
            "1. Primary Request and Intent:\n   keep user intent"
        );

        let with_instructions = assemble::compact_summary_message_text(
            "1. Primary Request and Intent:\n   keep user intent",
            &CompactSummaryRenderOptions {
                transcript_path: Some(r"C:\workspace\.astrcode\compact.jsonl".into()),
                custom_instructions: vec![
                    "keep plan checklist".into(),
                    "keep active agent handles".into(),
                ],
            },
        );
        assert!(with_instructions.contains("Extension instructions to preserve:"));
        assert_eq!(
            assemble::parse_compact_summary_message(&with_instructions)
                .unwrap()
                .summary,
            "1. Primary Request and Intent:\n   keep user intent"
        );
    }

    #[test]
    fn compact_prompts_keep_the_required_analysis_and_summary_contract() {
        let settings = ContextSettings::default();
        let prompt =
            prompt::render_compact_contract(&plan::CompactPromptMode::Fresh, &settings, None, &[]);
        for section in parse::REQUIRED_SUMMARY_SECTIONS {
            assert!(prompt.contains(section), "missing {section}");
        }
        assert!(prompt.contains("<summary>"));
        assert!(prompt.contains("<analysis>"));
        assert!(prompt.contains("scratchpad"));
        assert!(!prompt.contains("<recent_user_context_digest>"));

        let repair = prompt::render_compact_contract(
            &plan::CompactPromptMode::Fresh,
            &settings,
            Some("missing section"),
            &[],
        );
        assert!(
            repair.contains("Return one <analysis> scratchpad block followed by the <summary>")
        );
        assert!(!repair.contains("Return the <summary> block exactly"));
    }

    #[test]
    fn compact_keeps_recent_user_turns_and_builds_context_message() {
        let messages = vec![
            LlmMessage::user("old one"),
            LlmMessage::assistant("answer"),
            LlmMessage::user("old two"),
            LlmMessage::assistant("answer"),
            LlmMessage::user("recent"),
        ];
        let result = compact_messages_with_render_options_and_keep(
            &messages,
            None,
            &Default::default(),
            None,
        )
        .unwrap();

        assert_eq!(result.messages_removed, 4);
        assert_eq!(result.retained_messages.len(), 1);
        assert_eq!(visible_message_text(&result.retained_messages[0]), "recent");
        assert!(crate::is_compact_summary_message(
            &result.summary_messages[0]
        ));
        assert!(visible_message_text(&result.summary_messages[0]).contains("Summary:\n"));
    }

    #[test]
    fn compact_turn_split_ignores_synthetic_summary_messages() {
        let messages = vec![
            LlmMessage::user(assemble::compact_summary_message_text(
                "old compacted work",
                &CompactSummaryRenderOptions::default(),
            )),
            LlmMessage::user("old real"),
            LlmMessage::assistant("answer"),
            LlmMessage::user("recent real"),
        ];
        let result = compact_messages_with_render_options_and_keep(
            &messages,
            None,
            &Default::default(),
            None,
        )
        .unwrap();

        assert_eq!(result.retained_messages.len(), 1);
        assert_eq!(
            visible_message_text(&result.retained_messages[0]),
            "recent real"
        );
        assert_eq!(result.messages_removed, 2);
    }

    #[test]
    fn can_split_after_rejects_unsafe_boundaries() {
        let messages = vec![
            LlmMessage::user("u1"),
            LlmMessage::assistant("a1"),
            LlmMessage::user("u2"),
            assistant_tool_call("call-1", "tool", json!({})),
            LlmMessage::tool("tool", "call-1", "ok", false),
            LlmMessage::user("u3"),
        ];
        assert!(!can_split_after(&messages, 0));
        assert!(!can_split_after(&messages, 2));
        assert!(!can_split_after(&messages, 3));
        assert!(can_split_after(&messages, 4));
    }

    #[test]
    fn split_compact_start_skips_unsafe_user_turn_boundary() {
        let messages = vec![
            LlmMessage::user("old"),
            LlmMessage::assistant("old answer"),
            LlmMessage::user("mid"),
            assistant_tool_call("c1", "read", json!({"path": "a"})),
            LlmMessage::user("recent"),
            LlmMessage::assistant("done"),
        ];
        assert!(!can_split_after(&messages, 3));
        let keep_start = split_compact_start(&messages, Some(1)).unwrap();
        assert_eq!(keep_start, 2);
        assert_eq!(visible_message_text(&messages[keep_start]), "mid");

        let with_tool_result = vec![
            LlmMessage::user("old"),
            LlmMessage::assistant("old answer"),
            LlmMessage::user("mid"),
            assistant_tool_call("c1", "read", json!({"path": "a"})),
            LlmMessage::tool("read", "c1", "done", false),
            LlmMessage::user("recent"),
        ];
        let turn_starts = user_turn_starts(&with_tool_result);
        assert!(!can_split_after(&with_tool_result, 3));
        assert_eq!(
            adjust_keep_start_to_safe_boundary(&with_tool_result, &turn_starts, 4),
            Some(2)
        );
    }

    #[test]
    fn compact_keep_recent_turns_supports_zero_and_exact_tail_count() {
        let messages = vec![
            LlmMessage::user("u1"),
            LlmMessage::assistant("a1"),
            LlmMessage::user("u2"),
            LlmMessage::assistant("a2"),
            LlmMessage::user("u3"),
            LlmMessage::assistant("a3"),
        ];

        let full = compact_messages_with_render_options_and_keep(
            &messages,
            None,
            &Default::default(),
            Some(0),
        )
        .unwrap();
        assert!(full.retained_messages.is_empty());
        assert_eq!(full.messages_removed, 6);

        let keep_two = compact_messages_with_render_options_and_keep(
            &messages,
            None,
            &Default::default(),
            Some(2),
        )
        .unwrap();
        assert_eq!(keep_two.retained_messages.len(), 4);
        assert_eq!(visible_message_text(&keep_two.retained_messages[0]), "u2");
        assert_eq!(keep_two.messages_removed, 2);

        let nothing = compact_messages_with_render_options_and_keep(
            &messages,
            None,
            &Default::default(),
            Some(3),
        );
        assert!(matches!(nothing, Err(CompactSkipReason::NothingToCompact)));
    }

    #[test]
    fn prompt_too_long_classifier_ignores_rate_limits() {
        assert!(is_prompt_too_long_message(
            "maximum context length exceeded"
        ));
        assert!(!is_prompt_too_long_message(
            "rate limit: too many tokens per minute"
        ));
    }

    #[test]
    fn parse_compact_output_accepts_required_nine_section_summary() {
        let parsed = parse_compact_output(valid_compact_summary()).unwrap();

        assert!(parsed.summary.contains("Primary Request and Intent"));
        assert!(!parsed.summary.contains("scratchpad"));
        assert!(!parsed.summary.contains("<analysis>"));
    }

    #[test]
    fn parse_compact_output_rejects_missing_required_section() {
        let raw = r#"
<summary>
1. Primary Request and Intent:
   preserve structure
</summary>
"#;

        let error = parse_compact_output(raw).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("compact summary missing required section title")
        );
    }

    #[tokio::test]
    async fn compact_request_closure_receives_forked_prompt() {
        let settings = ContextSettings::default();
        let messages = vec![
            LlmMessage::user("old user"),
            LlmMessage::assistant("old answer"),
            LlmMessage::user("recent user"),
        ];
        let captured = Arc::new(Mutex::new(None::<CompactLlmRequest>));
        let captured_for_request = Arc::clone(&captured);

        let result = compact_messages_with_request(
            &messages,
            Some("main system prompt"),
            &settings,
            &CompactSummaryRenderOptions {
                custom_instructions: vec![String::from("preserve compact instruction")],
                ..CompactSummaryRenderOptions::default()
            },
            None,
            move |request| {
                *captured_for_request.lock().unwrap() = Some(request);
                async { Ok(valid_compact_summary().to_string()) }
            },
        )
        .await
        .unwrap();

        assert_eq!(result.messages_removed, 2);
        let captured = captured.lock().unwrap();
        let request = captured.as_ref().unwrap();

        assert_eq!(request.durable_prefix_len, Some(3));
        assert_eq!(request.messages[0].role, LlmRole::System);
        assert_eq!(
            visible_message_text(&request.messages[0]),
            "main system prompt"
        );
        assert_eq!(request.messages.last().unwrap().role, LlmRole::User);
        let summary_request = visible_message_text(request.messages.last().unwrap());
        assert!(summary_request.contains("Do not call tools"));
        assert!(summary_request.contains("<analysis>"));
        assert!(summary_request.contains("1. Primary Request and Intent:"));
        assert!(summary_request.contains("<summary>"));
        assert!(summary_request.contains("preserve compact instruction"));
        assert!(!summary_request.contains("Current runtime system prompt"));
    }

    #[tokio::test]
    async fn compact_primary_preserves_raw_tool_transcript_and_ptl_falls_back_to_normalized() {
        let settings = ContextSettings::default();
        let messages = vec![
            LlmMessage::user("read a file"),
            LlmMessage {
                role: LlmRole::Assistant,
                content: vec![LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "call-read".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({ "path": "src/lib.rs" }),
                    raw_arguments: None,
                }],
                name: None,
                reasoning_content: None,
            },
            LlmMessage::tool("read", "call-read", "pub fn compact_fixture() {}", false),
            LlmMessage::assistant("The file defines compact_fixture."),
            LlmMessage::user("current request"),
        ];
        let requests = Arc::new(Mutex::new(Vec::<CompactLlmRequest>::new()));
        let requests_for_closure = Arc::clone(&requests);

        compact_messages_with_request(
            &messages,
            Some("sys"),
            &settings,
            &CompactSummaryRenderOptions::default(),
            None,
            move |request| {
                let attempt = {
                    let mut guard = requests_for_closure.lock().unwrap();
                    guard.push(request);
                    guard.len()
                };
                async move {
                    if attempt == 1 {
                        Err(LlmError::ContextWindowExceeded {
                            message: "prompt too long".into(),
                        }
                        .into())
                    } else {
                        Ok(valid_compact_summary().to_string())
                    }
                }
            },
        )
        .await
        .unwrap();

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        // 首次尝试保持原始 provider transcript 与 durable_prefix_len 以命中 KV cache。
        assert_eq!(requests[0].durable_prefix_len, Some(5));
        assert_eq!(requests[0].messages[1..5], messages[..4]);
        assert_eq!(requests[0].messages[3].role, LlmRole::Tool);

        // PTL 降级切回归一化纯文本转录，且不再声明共享前缀断点。
        assert_eq!(requests[1].durable_prefix_len, None);
        assert!(
            requests[1]
                .messages
                .iter()
                .all(|message| message.role != LlmRole::Tool)
        );
        assert!(requests[1].messages.iter().any(|message| {
            visible_message_text(message).contains("tool read result")
                && visible_message_text(message).contains("pub fn compact_fixture()")
        }));
    }

    #[tokio::test]
    async fn compact_prompt_too_long_drops_oldest_api_round_and_retries() {
        let settings = ContextSettings::default();
        let messages = vec![
            LlmMessage::user("round one user"),
            LlmMessage::assistant("round one assistant"),
            LlmMessage::user("round two user"),
            LlmMessage::assistant("round two assistant"),
            LlmMessage::user("round three user"),
            LlmMessage::assistant("round three assistant"),
            LlmMessage::user("current user"),
        ];
        let attempts = Arc::new(Mutex::new(0usize));
        let requests = Arc::new(Mutex::new(Vec::<CompactLlmRequest>::new()));
        let attempts_for_request = Arc::clone(&attempts);
        let requests_for_request = Arc::clone(&requests);

        let result = compact_messages_with_request(
            &messages,
            None,
            &settings,
            &CompactSummaryRenderOptions::default(),
            None,
            move |request| {
                requests_for_request.lock().unwrap().push(request);
                let attempts = Arc::clone(&attempts_for_request);
                async move {
                    let mut attempts = attempts.lock().unwrap();
                    *attempts += 1;
                    if *attempts == 1 {
                        Err(LlmError::ContextWindowExceeded {
                            message: "compact request exceeded context".into(),
                        }
                        .into())
                    } else {
                        Ok(valid_compact_summary().to_string())
                    }
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(result.messages_removed, 6);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].durable_prefix_len, Some(6));
        assert!(
            requests[0]
                .messages
                .iter()
                .any(|message| { visible_message_text(message).contains("round one user") })
        );
        assert_eq!(requests[1].durable_prefix_len, None);
        assert!(!requests[1].messages.iter().any(|message| {
            visible_message_text(message).contains("round one user")
                || visible_message_text(message).contains("round one assistant")
        }));
        assert!(
            requests[1]
                .messages
                .iter()
                .any(|message| { visible_message_text(message).contains("round two user") })
        );
    }

    #[test]
    fn single_turn_multi_step_compacts_earlier_tool_rounds_and_keeps_recent_steps() {
        let messages = vec![
            LlmMessage::user("fix the authentication bug across the repo"),
            assistant_tool_call("c1", "read", json!({"path": "a.rs"})),
            LlmMessage::tool("read", "c1", "contents a", false),
            assistant_tool_call("c2", "read", json!({"path": "b.rs"})),
            LlmMessage::tool("read", "c2", "contents b", false),
            assistant_tool_call("c3", "read", json!({"path": "c.rs"})),
            LlmMessage::tool("read", "c3", "contents c", false),
            assistant_tool_call("c4", "read", json!({"path": "d.rs"})),
            LlmMessage::tool("read", "c4", "contents d", false),
        ];

        assert!(can_compact_messages(&messages, Some(1)));
        let result = compact_messages_with_render_options_and_keep(
            &messages,
            None,
            &Default::default(),
            Some(1),
        )
        .unwrap();

        // 保留最近 2 个完整 assistant+tool step（c3, c4），压缩前 2 步及原始 user prompt。
        assert_eq!(result.messages_removed, 5);
        assert_eq!(result.retained_messages.len(), 4);
        assert_eq!(result.retained_messages[0].role, LlmRole::Assistant);
        assert_eq!(result.retained_messages[1].role, LlmRole::Tool);
        assert_eq!(result.retained_messages[2].role, LlmRole::Assistant);
        assert_eq!(result.retained_messages[3].role, LlmRole::Tool);
        assert!(crate::is_compact_summary_message(
            &result.summary_messages[0]
        ));
    }

    #[test]
    fn post_compact_single_turn_compacts_incrementally_with_zero_real_user_turns() {
        let mut messages = vec![LlmMessage::user(assemble::compact_summary_message_text(
            "previous summary of steps 1-2",
            &CompactSummaryRenderOptions::default(),
        ))];
        for index in 3..=6 {
            let call_id = format!("c{index}");
            messages.push(assistant_tool_call(
                &call_id,
                "read",
                json!({"path": format!("f{index}.rs")}),
            ));
            messages.push(LlmMessage::tool(
                "read",
                &call_id,
                format!("file {index}"),
                false,
            ));
        }

        assert!(can_compact_messages(&messages, Some(1)));
        let result = compact_messages_with_render_options_and_keep(
            &messages,
            None,
            &Default::default(),
            Some(1),
        )
        .unwrap();

        // 保留最近 2 步（c5, c6），压缩 c3, c4（4 条可见消息；synthetic summary 不计入 removed）。
        assert_eq!(result.messages_removed, 4);
        assert_eq!(result.retained_messages.len(), 4);
        assert_eq!(result.retained_messages[0].role, LlmRole::Assistant);

        // 单步或零工具步仍不允许 auto 切分（防止压缩模型尚未看到的唯一工具结果）。
        let single_step = vec![
            LlmMessage::user("task"),
            assistant_tool_call("c1", "read", json!({"path": "only.rs"})),
            LlmMessage::tool("read", "c1", "big output", false),
        ];
        assert!(!can_compact_messages(&single_step, Some(1)));
        assert!(can_compact_messages(&single_step, Some(0)));
    }

    #[test]
    fn deterministic_fallback_preserves_initial_user_prompt_past_twelve_messages() {
        let mut messages = vec![LlmMessage::user("PRIMARY_GOAL_DO_NOT_LOSE")];
        for index in 0..10 {
            let call_id = format!("c{index}");
            messages.push(assistant_tool_call(&call_id, "read", json!({})));
            messages.push(LlmMessage::tool(
                "read",
                &call_id,
                format!("output {index}"),
                false,
            ));
        }
        let summary = summarize_prefix(&messages);
        assert!(
            summary.contains("PRIMARY_GOAL_DO_NOT_LOSE"),
            "deterministic fallback must preserve the primary user prompt: {summary}"
        );
    }

    #[tokio::test]
    async fn parse_failure_fallback_reports_failed_llm_attempt_for_circuit_breaker() {
        let settings = ContextSettings {
            compact_max_retry_attempts: 1,
            ..ContextSettings::default()
        };
        let messages = vec![
            LlmMessage::user("old"),
            LlmMessage::assistant("answer"),
            LlmMessage::user("recent"),
        ];
        let execution = compact_messages_with_fallback(
            &messages,
            None,
            &settings,
            &CompactSummaryRenderOptions::default(),
            Some(1),
            |_| async { Ok("unstructured garbage without summary tags".to_string()) },
        )
        .await
        .unwrap();
        assert_eq!(execution.llm_attempt, LlmCompactAttempt::Failed);
    }

    #[tokio::test]
    async fn ptl_retry_scales_drop_stride_on_long_single_turn_history() {
        let settings = ContextSettings::default();
        let mut messages = vec![LlmMessage::user("long autonomous task")];
        for index in 0..12 {
            let call_id = format!("c{index}");
            messages.push(assistant_tool_call(
                &call_id,
                "read",
                json!({"path": format!("file_{index}.rs")}),
            ));
            messages.push(LlmMessage::tool(
                "read",
                &call_id,
                format!("marker_round_{index}"),
                false,
            ));
        }

        let requests = Arc::new(Mutex::new(Vec::<CompactLlmRequest>::new()));
        let requests_clone = Arc::clone(&requests);
        let result = compact_messages_with_request(
            &messages,
            None,
            &settings,
            &CompactSummaryRenderOptions::default(),
            Some(1),
            move |request| {
                let attempt = {
                    let mut guard = requests_clone.lock().unwrap();
                    guard.push(request);
                    guard.len()
                };
                async move {
                    if attempt <= 2 {
                        Err(LlmError::ContextWindowExceeded {
                            message: "prompt too long".into(),
                        }
                        .into())
                    } else {
                        Ok(valid_compact_summary().to_string())
                    }
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(result.retained_messages.len(), 4);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        // 第 3 次请求（PTL 重试 #2）应按比例裁剪至少 1/3 轮次，而非仅多裁 1 条消息。
        assert!(
            requests[2].messages.len() + 4 <= requests[1].messages.len(),
            "second PTL retry should shed substantial history: req1={} req2={}",
            requests[1].messages.len(),
            requests[2].messages.len()
        );
    }
}
