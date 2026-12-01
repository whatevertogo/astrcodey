use astrcode_core::llm::LlmMessage;
use astrcode_session_projection::SessionSummary;

#[derive(Debug, Default)]
pub struct SessionCatalog {
    pub summaries: Vec<SessionSummary>,
    pub unsupported_log_count: u32,
    pub corrupt_log_count: u32,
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
