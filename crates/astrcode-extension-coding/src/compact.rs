//! Coding-owned context retained across transcript compaction.

use std::collections::{HashMap, HashSet};

use astrcode_extension_sdk::{
    extension::{
        CompactContributions, CompactRetainedContext, ExtensionCall, ExtensionError,
        PreCompactContext, PreCompactHandler, PreCompactResult, Registrar,
    },
    host::{HostWorkspaceReadOutput, HostWorkspaceReadRequest},
    llm::{LlmContent, LlmMessage, LlmRole},
};

const READ_TOOL_NAME: &str = "read";
const EDIT_TOOL_NAME: &str = "edit";
const WRITE_TOOL_NAME: &str = "write";
const PATCH_TOOL_NAME: &str = "patch";
const COMPACT_PRIORITY: i32 = 50;

pub(super) fn register(registrar: &mut Registrar) {
    registrar.on_pre_compact(
        COMPACT_PRIORITY,
        std::sync::Arc::new(CodingPreCompactHandler),
    );
}

struct CodingPreCompactHandler;

#[async_trait::async_trait]
impl PreCompactHandler for CodingPreCompactHandler {
    async fn handle(&self, ctx: PreCompactContext) -> Result<PreCompactResult, ExtensionError> {
        let paths = recent_successful_file_paths(ctx.source_messages(), ctx.retained_file_limit());
        if paths.is_empty() {
            return Ok(PreCompactResult::Allow);
        }

        let workspace = ctx.host().workspace()?;
        let mut retained_context = Vec::with_capacity(paths.len());
        for path in paths {
            let output = workspace.read(HostWorkspaceReadRequest::new(&path)).await;
            let Ok(HostWorkspaceReadOutput::Text { content, .. }) = output else {
                continue;
            };
            retained_context.push(CompactRetainedContext::File { path, content });
        }

        if retained_context.is_empty() {
            Ok(PreCompactResult::Allow)
        } else {
            Ok(PreCompactResult::Contributions(CompactContributions {
                instructions: Vec::new(),
                retained_context,
            }))
        }
    }
}

fn recent_successful_file_paths(messages: &[LlmMessage], limit: usize) -> Vec<String> {
    let mut calls: HashMap<&str, Vec<String>> = HashMap::new();
    let mut successful_paths = Vec::new();

    for message in messages {
        match message.role {
            LlmRole::Assistant => {
                for content in &message.content {
                    let LlmContent::ToolCall {
                        call_id,
                        name,
                        arguments,
                        ..
                    } = content
                    else {
                        continue;
                    };
                    match name.as_str() {
                        READ_TOOL_NAME | EDIT_TOOL_NAME | WRITE_TOOL_NAME => {
                            if let Some(path) =
                                arguments.get("path").and_then(serde_json::Value::as_str)
                            {
                                calls.insert(call_id.as_str(), vec![path.to_owned()]);
                            }
                        },
                        PATCH_TOOL_NAME => {
                            if let Some(patch) =
                                arguments.get("patch").and_then(serde_json::Value::as_str)
                                && let Ok(entries) =
                                    astrcode_extension_sdk::host::analyze_unified_diff_paths(patch)
                            {
                                let paths: Vec<String> = entries
                                    .into_iter()
                                    .filter_map(|entry| entry.new_path.or(entry.old_path))
                                    .collect();
                                if !paths.is_empty() {
                                    calls.insert(call_id.as_str(), paths);
                                }
                            }
                        },
                        _ => {},
                    }
                }
            },
            LlmRole::Tool => {
                let is_file_tool = matches!(
                    message.name.as_deref(),
                    Some(READ_TOOL_NAME | EDIT_TOOL_NAME | WRITE_TOOL_NAME | PATCH_TOOL_NAME)
                );
                if !is_file_tool {
                    continue;
                }
                for content in &message.content {
                    let LlmContent::ToolResult {
                        tool_call_id,
                        is_error: false,
                        ..
                    } = content
                    else {
                        continue;
                    };
                    if let Some(paths) = calls.get(tool_call_id.as_str()) {
                        successful_paths.extend(paths.iter().cloned());
                    }
                }
            },
            _ => {},
        }
    }

    let mut seen = HashSet::new();
    let mut selected = successful_paths
        .into_iter()
        .rev()
        .filter(|path| seen.insert(path.clone()))
        .take(limit)
        .collect::<Vec<_>>();
    selected.reverse();
    selected
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn file_call(tool_name: &str, call_id: &str, path: &str) -> LlmMessage {
        LlmMessage {
            role: LlmRole::Assistant,
            content: vec![LlmContent::ToolCall {
                provider_call_id: None,
                call_id: call_id.into(),
                name: tool_name.into(),
                arguments: json!({ "path": path }),
                raw_arguments: None,
            }],
            name: None,
            reasoning_content: None,
        }
    }

    #[test]
    fn recent_paths_require_success_and_include_read_edit_write_in_latest_unique_order() {
        let messages = vec![
            file_call(READ_TOOL_NAME, "one", "src/one.rs"),
            LlmMessage::tool(READ_TOOL_NAME, "one", "old", false),
            file_call(READ_TOOL_NAME, "bad", "src/bad.rs"),
            LlmMessage::tool(READ_TOOL_NAME, "bad", "error", true),
            file_call(EDIT_TOOL_NAME, "again", "src/one.rs"),
            LlmMessage::tool(EDIT_TOOL_NAME, "again", "edited", false),
            file_call(WRITE_TOOL_NAME, "two", "src/two.rs"),
            LlmMessage::tool(WRITE_TOOL_NAME, "two", "written", false),
        ];

        assert_eq!(
            recent_successful_file_paths(&messages, 2),
            ["src/one.rs", "src/two.rs"]
        );
    }
}
