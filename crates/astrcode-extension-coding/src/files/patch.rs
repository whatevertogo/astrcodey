use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use astrcode_extension_sdk::{
    extension::{ExtensionCall, ExtensionError, ToolContext, ToolHandler, ToolPlanContext},
    host::{
        HostWorkspaceApplyPatchRequest, HostWorkspacePatchChangeKind, analyze_unified_diff_paths,
    },
    hostpaths::resolve_path,
    tool::{ResourceAccess, ToolDefinition, ToolExecutionResult, ToolOrigin, ToolPlan, ToolResult},
};
use serde::Deserialize;

use crate::invalid_input;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchArgs {
    patch: String,
}

pub(super) struct PatchHandler;

#[async_trait::async_trait]
impl ToolHandler for PatchHandler {
    async fn plan(&self, context: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        let args: PatchArgs = context.arguments()?;
        let paths = analyze_unified_diff_paths(&args.patch).map_err(|error| {
            invalid_input(
                error.to_string(),
                "provide a complete unified diff with ---/+++ file headers",
            )
        })?;
        let mut seen = BTreeSet::new();
        let accesses = paths
            .into_iter()
            .flat_map(|paths| [paths.old_path, paths.new_path])
            .flatten()
            .map(|path| resolve_path(context.working_dir(), Path::new(&path)))
            .filter(|path| seen.insert(path.clone()))
            .map(ResourceAccess::read_write_file);
        Ok(ToolPlan::new(accesses))
    }

    async fn execute(&self, context: ToolContext) -> Result<ToolExecutionResult, ExtensionError> {
        let args: PatchArgs = context.arguments()?;
        let output = context
            .host()
            .workspace()?
            .apply_patch(HostWorkspaceApplyPatchRequest { patch: args.patch })
            .await?;
        let applied = output
            .changes
            .iter()
            .filter(|change| change.applied)
            .count();
        let failed = output.changes.len().saturating_sub(applied);
        let validation_errors = output
            .changes
            .iter()
            .filter(|change| change.error.is_some())
            .count();
        let files = output
            .changes
            .iter()
            .map(|change| {
                serde_json::json!({
                    "path": change.path,
                    "changeType": kind_name(change.kind),
                    "applied": change.applied,
                    "summary": change.summary,
                    "error": change.error,
                })
            })
            .collect::<Vec<_>>();
        let header = if failed == 0 {
            format!(
                "patch: {applied}/{} files changed successfully",
                output.changes.len()
            )
        } else if applied == 0 {
            format!(
                "patch: no files changed ({validation_errors} of {} file(s) failed validation)",
                output.changes.len()
            )
        } else {
            format!(
                "patch: {applied}/{} files changed, {failed} failed during write",
                output.changes.len()
            )
        };
        let content = format_patch_content(&header, &output.changes);
        let metadata = BTreeMap::from([
            ("filesChanged".into(), serde_json::json!(applied)),
            ("filesApplied".into(), serde_json::json!(applied)),
            ("filesFailed".into(), serde_json::json!(failed)),
            ("files".into(), serde_json::json!(files)),
        ]);
        let mut result = ToolResult::success(content).with_metadata(metadata);
        if failed > 0 {
            result.is_error = true;
            result.error = output
                .changes
                .iter()
                .find_map(|change| change.error.clone())
                .or_else(|| Some(format!("{failed} file(s) failed to apply")));
        }
        Ok(result.into())
    }
}

fn format_patch_content(
    header: &str,
    changes: &[astrcode_extension_sdk::host::HostWorkspacePatchChange],
) -> String {
    if changes.is_empty() {
        return header.to_owned();
    }
    let mut lines = Vec::with_capacity(changes.len() + 1);
    lines.push(header.to_owned());
    for change in changes {
        let kind = kind_name(change.kind);
        if let Some(error) = &change.error {
            lines.push(format!("- FAILED ({kind}) {}: {error}", change.path));
        } else if change.applied {
            if change.summary.trim().is_empty() {
                lines.push(format!("- {kind} {}", change.path));
            } else {
                lines.push(format!("- {kind} {}: {}", change.path, change.summary));
            }
        } else {
            lines.push(format!("- skipped ({kind}) {}", change.path));
        }
    }
    lines.join("\n")
}

const fn kind_name(kind: HostWorkspacePatchChangeKind) -> &'static str {
    match kind {
        HostWorkspacePatchChangeKind::Created => "created",
        HostWorkspacePatchChangeKind::Updated => "updated",
        HostWorkspacePatchChangeKind::Deleted => "deleted",
    }
}

pub(super) fn definition() -> ToolDefinition {
    ToolDefinition {
        name: "patch".into(),
        description: concat!(
            "Apply a unified diff across one or more files.\n\n",
            "When NOT to use:\n- Single small replacement → `edit`\n- New file creation → \
             `write`\n\n",
            "Tips:\n- One diff can touch multiple files; all files are validated before any file \
             is written (no partial writes on validation failure)\n",
            "- Format: `---` / `+++` headers and `@@` hunk markers\n",
            "- Context must match the current file exactly; re-read first."
        )
        .into(),
        strict: true,
        origin: ToolOrigin::Bundled,
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "patch": { "type": "string", "description": "Unified diff text. New file uses --- /dev/null; deletion uses +++ /dev/null." }
            },
            "required": ["patch"],
            "additionalProperties": false
        }),
    }
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::host::HostWorkspacePatchChange;

    use super::*;

    #[test]
    fn format_patch_content_surfaces_per_file_errors_and_summaries() {
        let rendered = format_patch_content(
            "patch: no files changed (1 of 2 file(s) failed validation)",
            &[
                HostWorkspacePatchChange {
                    kind: HostWorkspacePatchChangeKind::Updated,
                    path: "src/ok.rs".into(),
                    applied: false,
                    summary: "+1 -1".into(),
                    error: None,
                },
                HostWorkspacePatchChange {
                    kind: HostWorkspacePatchChangeKind::Updated,
                    path: "src/fail.rs".into(),
                    applied: false,
                    summary: String::new(),
                    error: Some("hunk 1 context mismatch at line 42".into()),
                },
            ],
        );
        assert!(
            rendered.contains("FAILED (updated) src/fail.rs: hunk 1 context mismatch at line 42")
        );
        assert!(rendered.contains("skipped (updated) src/ok.rs"));
    }
}
