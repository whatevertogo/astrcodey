//! Tool definitions and handlers for switchMode and upsertSessionPlan.

use std::{path::Path, sync::Arc};

use astrcode_extension_sdk::{
    extension::ExtensionError,
    tool::{ToolDefinition, ToolOrigin, ToolResult, ToolWorkbenchViewRef, tool_metadata},
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    PLAN_WORKBENCH_VIEW_ID, PLAN_WORKBENCH_VIEW_TITLE,
    catalog::{ModeCatalog, ModeId, validate_transition},
    prompts, store,
};

// ─── Tool Names ──────────────────────────────────────────────────────────

pub(crate) const SWITCH_MODE_TOOL_NAME: &str = "switchMode";
pub(crate) const UPSERT_PLAN_TOOL_NAME: &str = "upsertSessionPlan";

// ─── Tool Definitions ────────────────────────────────────────────────────

pub(crate) fn switch_mode_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: SWITCH_MODE_TOOL_NAME.into(),
        description: ("Switch agent mode: \"code\" (default, full execution) or \"plan\" \
                       (read-only planning).\n\nWhen NOT to switch to plan:\n- Single-file \
                       fixes, bug fixes with clear cause, small config changes\n- Task scope and \
                       target files are already clear\n\nTips:\n- New feature or multi-file \
                       change\n- Ambiguous scope: unclear modules or approach\n- User says \
                       \"plan\", \"design\", \"how would you approach\", \"think about\", or \
                       describes work without \"just do it\"\n- Risky changes: shared \
                       infrastructure, migrations, public APIs\n\nSet `requireApproval: true` \
                       when the user explicitly asked for a plan. Default: false (proceed \
                       directly after planning).")
            .into(),
        parameters: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "mode": {
                    "type": "string",
                    "enum": ["code", "plan"],
                    "description": "Target mode."
                },
                "requireApproval": {
                    "type": "boolean",
                    "description": "Set to true when the user explicitly asked for a plan. \
                                    When true, the plan must be presented to the user for review \
                                    before implementation begins. Default: false."
                }
            },
            "required": ["mode"]
        }),
        strict: true,
        origin: ToolOrigin::Bundled,
    }
}

pub(crate) fn upsert_plan_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: UPSERT_PLAN_TOOL_NAME.into(),
        description: "Create or update the session plan (plan mode only).\n\nProvide full plan \
                      markdown in `content`. Structure the plan so it is concrete, ordered, and \
                      executable for the current task."
            .into(),
        parameters: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "content": {
                    "type": "string",
                    "description": "Full plan markdown for the current session task."
                }
            },
            "required": ["content"]
        }),
        strict: true,
        origin: ToolOrigin::Bundled,
    }
}

// ─── Handlers ────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SwitchModeArgs {
    mode: String,
    #[serde(default)]
    require_approval: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct UpsertPlanArgs {
    content: String,
}

pub(crate) fn validate_switch_mode_args(
    args: &SwitchModeArgs,
    catalog: &ModeCatalog,
) -> Result<(), ExtensionError> {
    let target_id = ModeId::from_raw(&args.mode);
    if catalog.get(&target_id).is_none() {
        return Err(ExtensionError::invalid_input(
            format!("unknown target mode '{}'", args.mode),
            Some("set mode to 'code' or 'plan'".into()),
        ));
    }
    Ok(())
}

pub(crate) fn validate_upsert_plan_args(args: &UpsertPlanArgs) -> Result<(), ExtensionError> {
    if args.content.trim().is_empty() {
        return Err(ExtensionError::invalid_input(
            "plan content cannot be empty",
            Some("provide non-empty markdown content for the session plan".into()),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModeTransitionSource {
    SlashCommand,
    ToolCall { require_approval: bool },
}

enum SwitchModeStep {
    AlreadyInMode { current_mode: String },
    GateBlocked { mode_name: String },
    Switched { from: ModeId, to: ModeId },
}

/// Transition context messages for mode entry/exit.
fn transition_context(from: &ModeId, to: &ModeId, user_initiated: bool) -> Option<String> {
    match (from.as_str(), to.as_str()) {
        ("code", "plan") => Some(prompts::plan_entry_prompt().trim().to_string()),
        ("plan", "code") if user_initiated => Some(prompts::plan_exit_prompt().trim().to_string()),
        ("plan", "code") => Some(
            "The session has exited plan mode and is now back in code mode.\n\nProceed with \
             implementing the plan directly. No user approval is needed."
                .to_string(),
        ),
        _ => None,
    }
}

fn apply_validated_transition(
    state: &mut store::ModeState,
    current_id: &ModeId,
    target_id: &ModeId,
    source: ModeTransitionSource,
) {
    let exit_requires_approval = match source {
        ModeTransitionSource::SlashCommand => false,
        ModeTransitionSource::ToolCall { .. } => state.user_initiated,
    };
    state.previous_mode = Some(state.current_mode.clone());
    state.current_mode = target_id.as_str().to_string();
    state.user_initiated = match source {
        ModeTransitionSource::SlashCommand => target_id.as_str() == "plan",
        ModeTransitionSource::ToolCall { require_approval } => {
            target_id.as_str() == "plan" && require_approval
        },
    };

    let context = transition_context(current_id, target_id, exit_requires_approval);
    state.replace_pending_transition(context);
}

pub(crate) fn apply_mode_transition(
    state: &mut store::ModeState,
    catalog: &ModeCatalog,
    target_id: &ModeId,
    source: ModeTransitionSource,
) -> Result<bool, String> {
    let current_id = ModeId::from_raw(&state.current_mode);
    if current_id == *target_id {
        return Ok(false);
    }

    validate_transition(catalog, &current_id, target_id)?;
    apply_validated_transition(state, &current_id, target_id, source);
    Ok(true)
}

pub(crate) async fn handle_switch_mode(
    args: SwitchModeArgs,
    mode_root: &Path,
    plan_dir: &Path,
    catalog: &Arc<ModeCatalog>,
    state_cache: &store::ModeStateCache,
) -> Result<ToolResult, String> {
    let target_id = ModeId::from_raw(&args.mode);
    let target_id_for_update = target_id.clone();
    let plan_dir = plan_dir.to_path_buf();
    let catalog_for_update = Arc::clone(catalog);
    let require_approval = args.require_approval;
    let step = state_cache
        .update(mode_root, move |state| {
            let current_id = ModeId::from_raw(&state.current_mode);
            if current_id == target_id_for_update {
                return Ok((
                    false,
                    SwitchModeStep::AlreadyInMode {
                        current_mode: state.current_mode.clone(),
                    },
                ));
            }

            validate_transition(&catalog_for_update, &current_id, &target_id_for_update)?;

            let current_spec = catalog_for_update
                .get(&current_id)
                .ok_or_else(|| format!("unknown current mode '{current_id}'"))?;

            // Require a non-blank plan artifact before leaving plan mode.
            if current_spec.requires_plan_artifact
                && store::load_plan(&plan_dir)?.is_none_or(|plan| plan.trim().is_empty())
            {
                return Ok((
                    false,
                    SwitchModeStep::GateBlocked {
                        mode_name: current_spec.name.clone(),
                    },
                ));
            }

            apply_validated_transition(
                state,
                &current_id,
                &target_id_for_update,
                ModeTransitionSource::ToolCall { require_approval },
            );
            Ok((
                true,
                SwitchModeStep::Switched {
                    from: current_id,
                    to: target_id_for_update,
                },
            ))
        })
        .await?;

    match step {
        SwitchModeStep::AlreadyInMode { current_mode } => {
            let spec = catalog.get(&target_id);
            let mode_name = spec.map(|s| s.name.as_str()).unwrap_or(&args.mode);
            Ok(ToolResult::text(
                format!("Already in {mode_name} mode."),
                false,
                tool_metadata([
                    ("currentMode", json!(current_mode)),
                    ("targetMode", json!(args.mode)),
                ]),
            ))
        },
        SwitchModeStep::GateBlocked { mode_name } => Ok(ToolResult::text(
            format!(
                "Cannot exit {mode_name} mode: no plan artifact found. Create one with \
                 {UPSERT_PLAN_TOOL_NAME} first."
            ),
            true,
            tool_metadata([("gateBlocked", json!("no_plan_artifact"))]),
        )),
        SwitchModeStep::Switched { from, to } => {
            let target_spec = catalog
                .get(&to)
                .ok_or_else(|| format!("unknown target mode '{}'", args.mode))?;
            Ok(ToolResult::text(
                format!(
                    "Switched from {} to {} mode.{}",
                    from,
                    target_spec.name,
                    if target_spec.restricted_tools.is_empty() {
                        String::new()
                    } else {
                        format!(
                            " Restricted tools: {}.",
                            target_spec
                                .restricted_tools
                                .iter()
                                .map(|s| s.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    }
                ),
                false,
                tool_metadata([
                    ("fromMode", json!(from.to_string())),
                    ("toMode", json!(to.to_string())),
                ]),
            ))
        },
    }
}

enum UpsertPlanStep {
    NotInPlanMode { current_mode: String },
    Saved { is_create: bool, path: String },
}

pub(crate) async fn handle_upsert_plan(
    args: UpsertPlanArgs,
    mode_root: &Path,
    plan_dir: &Path,
    state_cache: &store::ModeStateCache,
) -> Result<ToolResult, String> {
    if args.content.trim().is_empty() {
        return Err("plan content cannot be empty".to_owned());
    }

    let plan_dir = plan_dir.to_path_buf();
    let content_for_write = args.content.clone();
    // Run mode verification and plan write under the mode-state file lock on a blocking thread
    // so concurrent `/mode code` transitions cannot race with plan creation.
    let step = state_cache
        .update(mode_root, move |state| {
            if state.current_mode != "plan" {
                return Ok((
                    false,
                    UpsertPlanStep::NotInPlanMode {
                        current_mode: state.current_mode.clone(),
                    },
                ));
            }
            let is_create =
                store::load_plan(&plan_dir)?.is_none_or(|existing| existing.trim().is_empty());
            let path = store::save_plan(&plan_dir, &content_for_write)?;
            Ok((false, UpsertPlanStep::Saved { is_create, path }))
        })
        .await?;

    let (is_create, path) = match step {
        UpsertPlanStep::NotInPlanMode { current_mode } => {
            return Ok(ToolResult::text(
                format!(
                    "{UPSERT_PLAN_TOOL_NAME} is only available in plan mode. Current mode: \
                     {current_mode}."
                ),
                true,
                tool_metadata([("currentMode", json!(current_mode))]),
            ));
        },
        UpsertPlanStep::Saved { is_create, path } => (is_create, path),
    };

    let operation = if is_create { "create" } else { "update" };
    Ok(ToolResult::text(
        if is_create {
            format!("Plan artifact created at {path}.")
        } else {
            format!("Plan artifact updated at {path}.")
        },
        false,
        tool_metadata([
            ("path", json!(path)),
            ("operation", json!(operation)),
            ("planContent", json!(args.content)),
        ]),
    )
    .with_workbench_view(
        ToolWorkbenchViewRef::new(PLAN_WORKBENCH_VIEW_ID).with_label(PLAN_WORKBENCH_VIEW_TITLE),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::builtin_catalog;

    #[tokio::test]
    async fn switch_idempotent_returns_message() {
        let dir = tempfile::tempdir().unwrap();
        let plan_dir = dir.path().join("plan");
        let catalog = Arc::new(builtin_catalog());
        let cache = store::ModeStateCache::default();

        let result = handle_switch_mode(
            serde_json::from_value(json!({ "mode": "code" })).unwrap(),
            &dir.path().join("mode"),
            &plan_dir,
            &catalog,
            &cache,
        )
        .await
        .expect("same mode should succeed");

        assert!(!result.is_error);
    }

    #[tokio::test]
    async fn exit_requires_plan_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let mode_root = dir.path().join("mode");
        let plan_dir = dir.path().join("plan");
        let catalog = Arc::new(builtin_catalog());
        let cache = store::ModeStateCache::default();

        let entered = handle_switch_mode(
            serde_json::from_value(json!({ "mode": "plan" })).unwrap(),
            &mode_root,
            &plan_dir,
            &catalog,
            &cache,
        )
        .await
        .unwrap();
        assert!(entered.content.contains(
            "edit, future_task, patch, sandbox_exec, sandbox_files, sandbox_python, shell, \
             shell_poll, shell_session, write"
        ));

        let result = handle_switch_mode(
            serde_json::from_value(json!({ "mode": "code" })).unwrap(),
            &mode_root,
            &plan_dir,
            &catalog,
            &cache,
        )
        .await
        .expect("should return result");
        assert!(result.is_error);
        assert!(result.content.contains("no plan artifact found"));

        // Whitespace-only plan on disk must not satisfy the exit gate either.
        store::save_plan(&plan_dir, "   \n\t  ").unwrap();
        let blank_exit = handle_switch_mode(
            serde_json::from_value(json!({ "mode": "code" })).unwrap(),
            &mode_root,
            &plan_dir,
            &catalog,
            &cache,
        )
        .await
        .expect("should return result");
        assert!(blank_exit.is_error);
        assert!(blank_exit.content.contains("no plan artifact found"));
    }

    #[tokio::test]
    async fn upsert_plan_creates_artifact_in_plan_mode_and_rejects_blank_plans() {
        let dir = tempfile::tempdir().unwrap();
        let mode_root = dir.path().join("mode");
        let plan_dir = dir.path().join("plan");
        let catalog = Arc::new(builtin_catalog());
        let cache = store::ModeStateCache::default();

        handle_switch_mode(
            serde_json::from_value(json!({ "mode": "plan" })).unwrap(),
            &mode_root,
            &plan_dir,
            &catalog,
            &cache,
        )
        .await
        .unwrap();

        for blank in ["", "   \n\t  "] {
            let err = handle_upsert_plan(
                serde_json::from_value(json!({ "content": blank })).unwrap(),
                &mode_root,
                &plan_dir,
                &cache,
            )
            .await
            .expect_err("blank plan must be rejected");
            assert!(err.contains("cannot be empty"));
        }
        assert!(store::load_plan(&plan_dir).unwrap().is_none());

        let plan = "# Plan: test plan\n\n## Goal\n\nDo something.\n";
        let result = handle_upsert_plan(
            serde_json::from_value(json!({ "content": plan })).unwrap(),
            &mode_root,
            &plan_dir,
            &cache,
        )
        .await
        .expect("upsert should succeed");

        assert!(!result.is_error);
        assert!(result.content.contains("created"));
        assert_eq!(
            result.workbench_view(),
            Some(ToolWorkbenchViewRef {
                extension_id: None,
                view_id: PLAN_WORKBENCH_VIEW_ID.into(),
                label: Some(PLAN_WORKBENCH_VIEW_TITLE.into()),
            })
        );
        assert!(store::load_plan(&plan_dir).unwrap().is_some());
    }

    #[tokio::test]
    async fn upsert_plan_rejects_in_code_mode() {
        let dir = tempfile::tempdir().unwrap();
        let mode_root = dir.path().join("mode");
        let plan_dir = dir.path().join("plan");
        let cache = store::ModeStateCache::default();

        let result = handle_upsert_plan(
            serde_json::from_value(json!({ "content": "## Goal\nTest" })).unwrap(),
            &mode_root,
            &plan_dir,
            &cache,
        )
        .await
        .expect("should return result");

        assert!(result.is_error);
        assert!(result.content.contains("only available in plan mode"));
        assert_eq!(result.workbench_view(), None);
    }

    #[tokio::test]
    async fn full_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mode_root = dir.path().join("mode");
        let plan_dir = dir.path().join("plan");
        let catalog = Arc::new(builtin_catalog());
        let cache = store::ModeStateCache::default();

        handle_switch_mode(
            serde_json::from_value(json!({ "mode": "plan" })).unwrap(),
            &mode_root,
            &plan_dir,
            &catalog,
            &cache,
        )
        .await
        .unwrap();

        let plan = "# Plan: full test\n\n## Goal\n\nDo something.\n";
        handle_upsert_plan(
            serde_json::from_value(json!({ "content": plan })).unwrap(),
            &mode_root,
            &plan_dir,
            &cache,
        )
        .await
        .unwrap();

        let exit = handle_switch_mode(
            serde_json::from_value(json!({ "mode": "code" })).unwrap(),
            &mode_root,
            &plan_dir,
            &catalog,
            &cache,
        )
        .await
        .unwrap();
        assert!(!exit.is_error);
        assert!(exit.content.contains("Switched from plan to Code"));

        let state = store::load_mode_state(&mode_root).await.unwrap();
        assert_eq!(state.current_mode, "code");
    }
}
