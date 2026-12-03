use astrcode_core::{event::Phase, llm::LlmMessage, types::SessionId};
use astrcode_session_projection::SessionSummary;

#[derive(Debug, Default)]
pub struct SessionCatalog {
    pub summaries: Vec<SessionSummary>,
    pub unsupported_log_count: u32,
    pub corrupt_log_count: u32,
}

/// 会话索引查询条件（用于全文检索、结构化筛选、按活跃时间倒序排序及分页）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionQuery {
    /// 全文检索关键字（匹配首条用户消息、对话摘录、工作目录与模型 ID）。
    pub text: Option<String>,
    /// 精确匹配工作目录。
    pub working_dir: Option<String>,
    /// 按父会话过滤：`Some(None)` 仅根会话，`Some(Some(id))` 仅指定父会话的子会话，`None` 不限。
    pub parent_session_id: Option<Option<SessionId>>,
    /// 精确匹配模型 ID。
    pub model_id: Option<String>,
    /// 精确匹配会话阶段。
    pub phase: Option<Phase>,
    /// 在未指定 `parent_session_id` 时是否包含嵌套子会话（默认 `false`，仅根会话）。
    pub include_subagents: bool,
    /// 最大返回条数；`None` 表示不限制。
    pub limit: Option<usize>,
    /// 分页偏移量（基于 `updated_at DESC, session_id ASC` 顺序）。
    pub offset: usize,
}

impl SessionQuery {
    pub(crate) fn includes_subagents(&self) -> bool {
        self.include_subagents || matches!(self.parent_session_id.as_ref(), Some(Some(_)))
    }

    /// 按与 SQLite 索引一致的语义对内存摘要执行结构化筛选与多词 AND 文本匹配。
    pub(crate) fn matches_summary(
        &self,
        summary: &SessionSummary,
        is_root: bool,
        search_text: &str,
    ) -> bool {
        if let Some(working_dir) = self.working_dir.as_deref()
            && summary.working_dir != working_dir
        {
            return false;
        }
        match self.parent_session_id.as_ref() {
            Some(None) if summary.parent_session_id.is_some() => return false,
            Some(Some(parent_id)) if summary.parent_session_id.as_ref() != Some(parent_id) => {
                return false;
            },
            None if !self.include_subagents && !is_root => return false,
            _ => {},
        }
        if let Some(model_id) = self.model_id.as_deref()
            && summary.model_id != model_id
        {
            return false;
        }
        if let Some(phase) = self.phase
            && summary.phase != phase
        {
            return false;
        }
        if let Some(text) = self
            .text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            let haystack = format!(
                "{} {} {} {}",
                summary.first_user_message.as_deref().unwrap_or(""),
                summary.working_dir,
                summary.model_id,
                search_text
            )
            .to_lowercase();
            for token in text.split_whitespace() {
                if !haystack.contains(&token.to_lowercase()) {
                    return false;
                }
            }
        }
        true
    }

    pub(crate) fn sort_and_paginate(
        &self,
        mut summaries: Vec<SessionSummary>,
    ) -> Vec<SessionSummary> {
        summaries.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.session_id.cmp(&right.session_id))
        });
        let paged = summaries.into_iter().skip(self.offset);
        match self.limit {
            Some(limit) => paged.take(limit).collect(),
            None => paged.collect(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompactSnapshotInput {
    pub trigger: String,
    pub model_id: String,
    pub working_dir: String,
    pub system_prompt: Option<String>,
    pub provider_messages: Vec<LlmMessage>,
}

#[derive(Debug, Clone)]
pub struct ToolResultArtifactInput {
    pub call_id: String,
    pub tool_name: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResultArtifactRef {
    pub bytes: usize,
    pub artifact_id: String,
}
