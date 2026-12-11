use std::{collections::BTreeMap, path::Path};

use astrcode_extension_sdk::{
    extension::{ExtensionCall, ExtensionError, ToolContext, ToolHandler, ToolPlanContext},
    host::{HostWorkspaceEditRequest, HostWorkspaceTextEdit},
    hostpaths::resolve_path,
    tool::{ResourceAccess, ToolDefinition, ToolExecutionResult, ToolOrigin, ToolPlan, ToolResult},
};
use serde::Deserialize;

use super::text_change_metadata;
use crate::invalid_input;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EditArgs {
    path: String,
    #[serde(default)]
    old_text: Option<String>,
    #[serde(default)]
    new_text: Option<String>,
    #[serde(default)]
    replace_all: bool,
    #[serde(default)]
    edits: Vec<TextEdit>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TextEdit {
    old_text: String,
    new_text: String,
    #[serde(default)]
    replace_all: bool,
}

impl EditArgs {
    fn into_host_request(self) -> HostWorkspaceEditRequest {
        HostWorkspaceEditRequest {
            path: self.path,
            old_text: self.old_text,
            new_text: self.new_text,
            replace_all: self.replace_all,
            edits: self
                .edits
                .into_iter()
                .map(|edit| HostWorkspaceTextEdit {
                    old_text: edit.old_text,
                    new_text: edit.new_text,
                    replace_all: edit.replace_all,
                })
                .collect(),
        }
    }
}

pub(super) struct EditHandler;

#[async_trait::async_trait]
impl ToolHandler for EditHandler {
    async fn plan(&self, context: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        let args: EditArgs = context.arguments()?;
        validate(&args)?;
        Ok(ToolPlan::new([ResourceAccess::read_write_file(
            resolve_path(context.working_dir(), Path::new(&args.path)),
        )]))
    }

    async fn execute(&self, context: ToolContext) -> Result<ToolExecutionResult, ExtensionError> {
        let args: EditArgs = context.arguments()?;
        validate(&args)?;
        let output = context
            .host()
            .workspace()?
            .edit(args.into_host_request())
            .await?;
        let mut metadata = text_change_metadata(&output.change);
        metadata.extend(BTreeMap::from([
            ("path".into(), serde_json::json!(output.path)),
            (
                "operationCount".into(),
                serde_json::json!(output.operation_count),
            ),
            (
                "replacements".into(),
                serde_json::json!(output.replacements),
            ),
        ]));
        let content = format_edit_summary(&output);
        Ok(ToolResult::success(content).with_metadata(metadata).into())
    }
}

const MAX_INLINE_EDIT_DIFF_CHARS: usize = 4_000;

fn format_edit_summary(output: &astrcode_extension_sdk::host::HostWorkspaceEditOutput) -> String {
    let mut summary = format!(
        "Edited {} ({} replacement{}, +{} / -{})",
        output.path,
        output.replacements,
        if output.replacements == 1 { "" } else { "s" },
        output.change.insertions,
        output.change.deletions,
    );
    if let Some(diff) = output
        .change
        .unified_diff
        .as_deref()
        .map(str::trim)
        .filter(|diff| !diff.is_empty())
    {
        let mut chars = diff.chars();
        let excerpt: String = chars.by_ref().take(MAX_INLINE_EDIT_DIFF_CHARS).collect();
        let truncated = chars.next().is_some() || output.change.diff_truncated;
        summary.push_str("\n\n");
        summary.push_str(&excerpt);
        if truncated {
            summary.push_str("\n[diff excerpt truncated]");
        }
    }
    summary
}

fn validate(args: &EditArgs) -> Result<(), ExtensionError> {
    if args.path.trim().is_empty() {
        return Err(invalid_input(
            "path cannot be empty",
            "provide a target file path",
        ));
    }
    let has_top_level = args.old_text.is_some() || args.new_text.is_some();
    if has_top_level && !args.edits.is_empty() {
        return Err(invalid_input(
            "use either oldText/newText or edits, not both",
            "provide one or more exact replacements copied from `read` output",
        ));
    }
    if args.edits.is_empty() && (args.old_text.is_none() || args.new_text.is_none()) {
        return Err(invalid_input(
            "oldText and newText are required when edits is empty",
            "provide one or more exact replacements copied from `read` output",
        ));
    }
    if args.old_text.as_deref() == Some("")
        || args.edits.iter().any(|edit| edit.old_text.is_empty())
    {
        return Err(invalid_input(
            "oldText cannot be empty",
            "provide one or more exact replacements copied from `read` output",
        ));
    }
    Ok(())
}

pub(super) fn definition() -> ToolDefinition {
    ToolDefinition {
        name: "edit".into(),
        description: concat!(
            "Exact string replacement in an existing file.\n\n",
            "When NOT to use:\n- New files → `write`\n- Multi-file changes → `patch`\n",
            "- Large rewrites of an existing file\n\n",
            "Tips:\n- Single-file, small, precise edits after `read`"
        )
        .into(),
        strict: true,
        origin: ToolOrigin::Bundled,
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Existing UTF-8 file to edit." },
                "oldText": { "type": "string", "description": "Exact text copied from read output, without line numbers." },
                "newText": { "type": "string", "description": "Replacement text." },
                "replaceAll": { "type": "boolean", "description": "Replace every occurrence." },
                "edits": {
                    "type": "array",
                    "description": "Multiple atomic replacements in order.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "oldText": { "type": "string" },
                            "newText": { "type": "string" },
                            "replaceAll": { "type": "boolean" }
                        },
                        "required": ["oldText", "newText"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["path"],
            "anyOf": [
                { "required": ["oldText", "newText"] },
                { "required": ["edits"] }
            ],
            "additionalProperties": false
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_summary_includes_replacement_counts_and_diff_excerpt() {
        let output = astrcode_extension_sdk::host::HostWorkspaceEditOutput {
            path: "src/lib.rs".into(),
            operation_count: 1,
            replacements: 2,
            change: astrcode_extension_sdk::host::HostWorkspaceTextChange {
                old_bytes: Some(20),
                new_bytes: 24,
                unified_diff: Some(
                    "--- src/lib.rs\n+++ src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n".into(),
                ),
                insertions: 1,
                deletions: 1,
                diff_truncated: false,
            },
        };
        let rendered = format_edit_summary(&output);
        assert!(rendered.contains("Edited src/lib.rs (2 replacements, +1 / -1)"));
        assert!(rendered.contains("-old\n+new"));
    }
}
