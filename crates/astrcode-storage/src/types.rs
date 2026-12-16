use astrcode_core::{
    event::Phase,
    llm::{LlmMessage, LlmRole},
    types::SessionId,
};
use astrcode_session_projection::{SessionReadModel, SessionSummary};

#[derive(Debug, Default, Clone, PartialEq)]
pub struct SessionCatalog {
    pub summaries: Vec<SessionSummary>,
    /// 符合当前查询条件的总会话数（未分页前）；无参列举时等于 `summaries.len()`。
    pub total_count: usize,
    /// 当前分页之后是否仍有更多匹配会话。
    pub has_more: bool,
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

    fn matches_structured(&self, summary: &SessionSummary, is_root: bool) -> bool {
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
        true
    }

    fn normalized_text_tokens(&self) -> Vec<String> {
        let Some(text) = self
            .text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        else {
            return Vec::new();
        };
        text.split_whitespace().map(str::to_lowercase).collect()
    }

    /// 对仅有摘要的记录（默认实现或 SQLite 不可用回退路径）执行结构化筛选与多词 AND 匹配。
    pub(crate) fn matches_summary(&self, summary: &SessionSummary, is_root: bool) -> bool {
        if !self.matches_structured(summary, is_root) {
            return false;
        }
        let tokens = self.normalized_text_tokens();
        if tokens.is_empty() {
            return true;
        }
        let haystack = summary_metadata_haystack(summary);
        tokens.iter().all(|token| haystack.contains(token))
    }

    /// 对内存热会话完整读模型执行匹配：无文本搜索时零分配，有文本搜索时覆盖全量对话消息。
    pub(crate) fn matches_read_model(
        &self,
        summary: &SessionSummary,
        model: &SessionReadModel,
        is_root: bool,
    ) -> bool {
        if !self.matches_structured(summary, is_root) {
            return false;
        }
        let mut remaining = self.normalized_text_tokens();
        if remaining.is_empty() {
            return true;
        }
        let metadata = summary_metadata_haystack(summary);
        remaining.retain(|token| !metadata.contains(token));
        if remaining.is_empty() {
            return true;
        }
        for sequenced in &model.model_context.messages {
            if !matches!(sequenced.message.role, LlmRole::User | LlmRole::Assistant) {
                continue;
            }
            let text = sequenced.message.joined_display_text(" ").to_lowercase();
            remaining.retain(|token| !text.contains(token));
            if remaining.is_empty() {
                return true;
            }
        }
        false
    }

    pub(crate) fn paginate_catalog(
        &self,
        mut summaries: Vec<SessionSummary>,
        total_count: usize,
        unsupported_log_count: u32,
        corrupt_log_count: u32,
    ) -> SessionCatalog {
        summaries.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.session_id.cmp(&right.session_id))
        });
        let paged = summaries.into_iter().skip(self.offset);
        let page: Vec<SessionSummary> = match self.limit {
            Some(limit) => paged.take(limit).collect(),
            None => paged.collect(),
        };
        let has_more = self.offset.saturating_add(page.len()) < total_count;
        SessionCatalog {
            summaries: page,
            total_count,
            has_more,
            unsupported_log_count,
            corrupt_log_count,
        }
    }
}

fn summary_metadata_haystack(summary: &SessionSummary) -> String {
    format!(
        "{} {} {}",
        summary.first_user_message.as_deref().unwrap_or(""),
        summary.working_dir,
        summary.model_id
    )
    .to_lowercase()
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

/// Hard upper bound for `SessionReader::search_messages` hits.
pub const MAX_SEARCH_MESSAGES_LIMIT: usize = 30;
/// Hard upper bound for adjacent context messages returned on each side of a hit.
pub const MAX_SEARCH_MESSAGES_CONTEXT_WINDOW: usize = 1;

/// Filter policy over `SessionSummary::source_extension` when searching historical messages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SessionSourceFilter {
    /// Only direct user-created sessions (`source_extension IS NULL`).
    #[default]
    UserOnly,
    /// Only sessions owned by a specific extension (`source_extension = id`).
    Extension(String),
    /// Any session regardless of `source_extension`.
    Any,
}

impl SessionSourceFilter {
    pub fn matches(&self, source_extension: Option<&str>) -> bool {
        match self {
            Self::UserOnly => source_extension.is_none(),
            Self::Extension(expected) => source_extension == Some(expected.as_str()),
            Self::Any => true,
        }
    }
}

/// Indexed message speaker role for message-level full-text search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionMessageRole {
    User,
    Assistant,
}

impl SessionMessageRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            _ => None,
        }
    }
}

/// Parameters for native message-level FTS5 search (`SessionReader::search_messages`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMessageQuery {
    pub query: String,
    pub working_dir: Option<String>,
    pub source_extension: SessionSourceFilter,
    pub session_ids: Option<Vec<SessionId>>,
    pub roles: Option<Vec<SessionMessageRole>>,
    pub time_from: Option<String>,
    pub time_to: Option<String>,
    /// Maximum hits returned (clamped to `1..=MAX_SEARCH_MESSAGES_LIMIT`).
    pub limit: usize,
    /// Number of adjacent indexed messages before/after each hit (`0` or `1`).
    pub context_window: usize,
}

impl SessionMessageQuery {
    pub fn effective_limit(&self) -> usize {
        if self.limit == 0 {
            10
        } else {
            self.limit.min(MAX_SEARCH_MESSAGES_LIMIT)
        }
    }

    pub fn effective_context_window(&self) -> usize {
        self.context_window.min(MAX_SEARCH_MESSAGES_CONTEXT_WINDOW)
    }
}

/// Short preview of an adjacent message within the same session (`context_window`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMessageContextEntry {
    pub seq: u64,
    pub message_id: Option<String>,
    pub role: SessionMessageRole,
    pub timestamp: String,
    pub text_preview: String,
}

/// One ranked hit returned by `SessionReader::search_messages`.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionMessageHit {
    pub session_id: SessionId,
    pub working_dir: String,
    pub source_extension: Option<String>,
    pub seq: u64,
    pub message_id: Option<String>,
    pub role: SessionMessageRole,
    pub timestamp: String,
    pub snippet: String,
    pub score: f64,
    pub context: Vec<SessionMessageContextEntry>,
}
