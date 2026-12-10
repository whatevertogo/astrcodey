//! 工具调用去重：同 step 复用只读并行结果，跨 step 检测死循环并注入提醒。

use std::{collections::HashMap, io, sync::Arc};

use astrcode_core::event::{CanonicalJson, Fnv1a64};

use crate::tool_types::ToolExecutionOutcome;

const MAX_REMINDER_ARGS_CHARS: usize = 200;

/// 同 step 内 `check_same_step` 的判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SameStepCheck {
    /// 首次出现，正常执行。
    Primary,
    /// 同 step 内重复，复用指定 Primary 的最终结果。
    Duplicate { primary_call_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CallKey {
    tool_name: Arc<str>,
    args_hash: u64,
    args_bytes: usize,
    /// 规范化参数 JSON 的前 `MAX_REMINDER_ARGS_CHARS`
    /// 个字符，既用于提醒文案也防止极低概率哈希碰撞。
    args_preview: Arc<str>,
    truncated: bool,
}

struct PrimaryRecord {
    key: CallKey,
    has_duplicate: bool,
    outcome: Option<ToolExecutionOutcome>,
}

/// 防止模型对相同 `(toolName, args)` 陷入死循环。
pub(crate) struct ToolCallDeduplicator {
    active_same_step_keys: HashMap<CallKey, String>,
    primary_records: HashMap<String, PrimaryRecord>,
    step_call_keys: Vec<CallKey>,
    consecutive_key: Option<CallKey>,
    consecutive_count: u32,
}

impl Default for ToolCallDeduplicator {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolCallDeduplicator {
    pub(crate) fn new() -> Self {
        Self {
            active_same_step_keys: HashMap::new(),
            primary_records: HashMap::new(),
            step_call_keys: Vec::new(),
            consecutive_key: None,
            consecutive_count: 0,
        }
    }

    /// 每个 agent step 开始时调用：清空同 step 状态。
    pub(crate) fn begin_step(&mut self) {
        self.active_same_step_keys.clear();
        self.primary_records.clear();
        self.step_call_keys.clear();
    }

    /// 遇到串行/可能产生副作用的工具时清空活跃同 step 查找表，防止后续只读调用复用过时结果，
    /// 同时保留此前已登记的 `primary_records` 以供该串行调用之前的重复调用正常结算。
    pub(crate) fn break_same_step_cache(&mut self) {
        self.active_same_step_keys.clear();
    }

    /// 对幂等并行工具做同 step 去重登记；返回是否应复用同 step 主调用结果。
    pub(crate) fn check_same_step(
        &mut self,
        call_id: &str,
        tool_name: &str,
        args: &serde_json::Value,
    ) -> SameStepCheck {
        let key = make_call_key(tool_name, args);

        match self.active_same_step_keys.entry(key.clone()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(call_id.to_string());
                self.primary_records
                    .entry(call_id.to_string())
                    .or_insert_with(|| PrimaryRecord {
                        key,
                        has_duplicate: false,
                        outcome: None,
                    });
                SameStepCheck::Primary
            },
            std::collections::hash_map::Entry::Occupied(entry) => {
                let primary_call_id = entry.get().clone();
                if let Some(record) = self.primary_records.get_mut(&primary_call_id) {
                    record.has_duplicate = true;
                }
                tracing::debug!(
                    call_id,
                    primary_call_id,
                    tool_name,
                    "same-step tool call deduplicated"
                );
                SameStepCheck::Duplicate { primary_call_id }
            },
        }
    }

    /// 登记未参与同 step 去重的调用（如串行变更工具），供跨 step 死循环检测统计。
    pub(crate) fn record_step_call(&mut self, tool_name: &str, args: &serde_json::Value) {
        self.step_call_keys.push(make_call_key(tool_name, args));
    }

    /// 在工具终态提交（含 PostToolUse 与大结果落盘）后调用：若 `call_id` 曾登记为同 step Primary，
    /// 写入复用结果、记录跨 step 统计并返回 `true`；否则返回 `false`。
    pub(crate) fn finalize_outcome(
        &mut self,
        call_id: &str,
        outcome: &ToolExecutionOutcome,
    ) -> bool {
        let Some(record) = self.primary_records.get_mut(call_id) else {
            return false;
        };

        if record.has_duplicate {
            record.outcome = Some(outcome.clone());
        }

        self.step_call_keys.push(record.key.clone());
        true
    }

    /// 同步取出同 step Primary 的最终结果（调用前并行批次已由 execute 阶段 flush 完成）。
    pub(crate) fn same_step_outcome(&self, primary_call_id: &str) -> ToolExecutionOutcome {
        let Some(record) = self.primary_records.get(primary_call_id) else {
            return deduplication_error("primary call is missing from the current step");
        };

        record
            .outcome
            .clone()
            .unwrap_or_else(|| deduplication_error("primary call did not produce a result"))
    }

    /// 每个 step 结束时更新跨 step 连续重复计数；无工具调用的 step 会打断连续重复计数。
    pub(crate) fn end_step(&mut self) {
        if self.step_call_keys.is_empty() {
            self.consecutive_key = None;
            self.consecutive_count = 0;
            return;
        }
        for key in self.step_call_keys.drain(..) {
            if self.consecutive_key.as_ref() == Some(&key) {
                self.consecutive_count += 1;
            } else {
                self.consecutive_key = Some(key);
                self.consecutive_count = 1;
            }
        }
    }

    /// 构建 LLM 请求前检查；连续 3 / 5 / ≥8 次重复时返回 `<system-reminder>` 文本。
    pub(crate) fn check_reminder(&self) -> Option<String> {
        let count = self.consecutive_count;
        let key = self.consecutive_key.as_ref()?;
        let tool_name = key.tool_name.as_ref();

        let reminder = match count {
            3 => "<system-reminder>You appear to be repeating the same tool call across multiple \
                  steps. Consider trying a different approach.</system-reminder>"
                .to_string(),
            5 => format!(
                "<system-reminder>Warning: you have called `{tool_name}` with identical arguments \
                 {count} times in recent steps. Vary your strategy.</system-reminder>"
            ),
            n if n >= 8 => {
                let suffix = if key.truncated { "...(truncated)" } else { "" };
                format!(
                    "<system-reminder>Critical: `{tool_name}` has been invoked {count} \
                     consecutive times with the same arguments: {}{suffix}. Stop repeating this \
                     call and change your approach.</system-reminder>",
                    key.args_preview
                )
            },
            _ => return None,
        };

        Some(reminder)
    }
}

fn deduplication_error(reason: &str) -> ToolExecutionOutcome {
    ToolExecutionOutcome::failed(format!("Tool deduplication failed: {reason}"))
}

/// 预览区最多收集 `MAX_REMINDER_ARGS_CHARS * 4 + 4` 字节（足以确保完整覆盖前 200 个 UTF-8 字符）。
const PREVIEW_BYTE_CAP: usize = MAX_REMINDER_ARGS_CHARS * 4 + 4;

/// 流式计算规范化 JSON 参数的哈希、字节数与前 `MAX_REMINDER_ARGS_CHARS` 字符预览，
/// 避免克隆整棵 `serde_json::Value` 树或分配完整参数字符串。
struct CanonicalKeyWriter {
    hasher: Fnv1a64,
    bytes: usize,
    preview_buf: Vec<u8>,
}

impl CanonicalKeyWriter {
    fn new() -> Self {
        Self {
            hasher: Fnv1a64::new(),
            bytes: 0,
            preview_buf: Vec::new(),
        }
    }

    fn finish_preview(&self) -> (String, bool) {
        // `serde_json` 输出合法 UTF-8；仅在达到 `PREVIEW_BYTE_CAP` 时可能截断最后一个多字节字符。
        let valid = match std::str::from_utf8(&self.preview_buf) {
            Ok(text) => text,
            Err(error) => {
                std::str::from_utf8(&self.preview_buf[..error.valid_up_to()]).unwrap_or_default()
            },
        };
        if let Some((cut, _)) = valid.char_indices().nth(MAX_REMINDER_ARGS_CHARS) {
            (valid[..cut].to_owned(), true)
        } else {
            (valid.to_owned(), self.bytes > valid.len())
        }
    }
}

impl io::Write for CanonicalKeyWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.hasher.update(buf);
        self.bytes = self.bytes.saturating_add(buf.len());
        let remaining = PREVIEW_BYTE_CAP.saturating_sub(self.preview_buf.len());
        if remaining > 0 {
            self.preview_buf
                .extend_from_slice(&buf[..remaining.min(buf.len())]);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn make_call_key(tool_name: &str, args: &serde_json::Value) -> CallKey {
    let mut writer = CanonicalKeyWriter::new();
    let _ = serde_json::to_writer(&mut writer, &CanonicalJson(args));
    let (args_preview, truncated) = writer.finish_preview();
    CallKey {
        tool_name: Arc::from(tool_name),
        args_hash: writer.hasher.finish(),
        args_bytes: writer.bytes,
        args_preview: Arc::from(args_preview),
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::tool::ToolResult;

    use super::*;

    fn sample_args() -> serde_json::Value {
        serde_json::json!({"path": "/tmp/a.rs", "pattern": "fn main"})
    }

    fn completed(content: &str) -> ToolExecutionOutcome {
        ToolExecutionOutcome::Completed(crate::tool_types::ToolResultCommit::from_execution_result(
            ToolResult::success(content).into(),
        ))
    }

    #[test]
    fn stable_json_key_is_order_independent() {
        let a = serde_json::json!({"b": 2, "a": 1});
        let b = serde_json::json!({"a": 1, "b": 2});
        assert_eq!(make_call_key("Read", &a), make_call_key("Read", &b));
    }

    #[test]
    fn same_step_second_call_is_duplicate_and_reuses_primary_outcome() {
        let mut dedup = ToolCallDeduplicator::new();
        dedup.begin_step();
        let args = sample_args();

        assert_eq!(
            dedup.check_same_step("primary", "Read", &args),
            SameStepCheck::Primary
        );
        assert_eq!(
            dedup.check_same_step("duplicate", "Read", &args),
            SameStepCheck::Duplicate {
                primary_call_id: "primary".into(),
            }
        );

        assert!(
            dedup.finalize_outcome(
                "primary",
                &ToolExecutionOutcome::Completed(
                    crate::tool_types::ToolResultCommit::from_execution_result(
                        ToolResult::success("file contents")
                            .with_duration_ms(Some(12))
                            .into(),
                    ),
                ),
            )
        );

        let ToolExecutionOutcome::Completed(duplicate) = dedup.same_step_outcome("primary") else {
            panic!("duplicate should reuse the completed result");
        };
        assert_eq!(duplicate.content, "file contents");
        assert_eq!(duplicate.duration_ms, Some(12));
    }

    #[test]
    fn break_same_step_cache_invalidates_future_reads_without_dropping_prior_primary_records() {
        let mut dedup = ToolCallDeduplicator::new();
        dedup.begin_step();
        let args = sample_args();

        assert_eq!(
            dedup.check_same_step("read-1", "Read", &args),
            SameStepCheck::Primary
        );
        assert_eq!(
            dedup.check_same_step("read-1-dup", "Read", &args),
            SameStepCheck::Duplicate {
                primary_call_id: "read-1".into(),
            }
        );
        dedup.break_same_step_cache();
        assert_eq!(
            dedup.check_same_step("read-2", "Read", &args),
            SameStepCheck::Primary
        );

        assert!(dedup.finalize_outcome("read-1", &completed("before write")));
        let ToolExecutionOutcome::Completed(reused) = dedup.same_step_outcome("read-1") else {
            panic!("prior primary should still serve its duplicate");
        };
        assert_eq!(reused.content, "before write");
    }

    #[test]
    fn cross_step_streak_resets_on_different_call_or_toolless_step() {
        let mut dedup = ToolCallDeduplicator::new();
        let args_a = sample_args();
        let args_b = serde_json::json!({"path": "/other.rs"});

        dedup.begin_step();
        dedup.check_same_step("c1", "Grep", &args_a);
        dedup.finalize_outcome("c1", &completed("ok"));
        dedup.end_step();

        dedup.begin_step();
        dedup.check_same_step("c2", "Read", &args_b);
        dedup.finalize_outcome("c2", &completed("ok"));
        dedup.end_step();
        assert_eq!(dedup.consecutive_count, 1);

        // Tool-less step breaks streak.
        dedup.begin_step();
        dedup.end_step();
        assert_eq!(dedup.consecutive_count, 0);
    }

    #[test]
    fn check_reminder_fires_at_thresholds_and_truncates_large_args() {
        let mut dedup = ToolCallDeduplicator::new();
        let large_args = serde_json::json!({"content": "x".repeat(500)});

        for step in 1..=8 {
            dedup.begin_step();
            dedup.record_step_call("write", &large_args);
            dedup.end_step();

            let reminder = dedup.check_reminder();
            match step {
                3 | 5 => assert!(reminder.is_some(), "step {step} should remind"),
                8 => {
                    let reminder = reminder.expect("step 8 should remind");
                    assert!(reminder.contains("...(truncated)"));
                    assert!(reminder.len() < 400);
                },
                _ => assert!(reminder.is_none(), "step {step} should not remind"),
            }
        }
    }

    #[test]
    fn missing_duplicate_state_returns_error_result() {
        let dedup = ToolCallDeduplicator::new();

        let ToolExecutionOutcome::Failed { error, .. } = dedup.same_step_outcome("missing") else {
            panic!("missing duplicate state should fail");
        };

        assert!(error.contains("primary call is missing"));
    }
}
