//! astrcode-extension-mode — Agent running mode switching (code / plan).
//!
//! Provides a mode system that controls agent behavior at runtime:
//! - **Code mode** (default): full tool access, allows delegation. No prompt injection needed.
//! - **Plan mode**: full tool access, produces a structured plan artifact.
//!
//! Mode instructions are injected via `BeforeProviderRequest` as user messages on transition,
//! keeping the system prompt stable so KV cache is preserved across mode switches.
//! Tool restrictions are enforced by `PreToolUse` blocking.
//!
//! Tools:
//! - `switchMode`: switch between code and plan modes, with exit gate in plan mode
//! - `upsertSessionPlan`: create or update the session plan artifact (plan mode only)
//!
//! Mode state: `<session>/extension_data/astrcode-mode/mode/mode-state.json`
//! Plan artifact: `<session>/extension_data/astrcode-mode/plan/plan.md`

mod catalog;
mod prompts;
mod store;
mod tools;

use std::{path::Path, sync::Arc};

use astrcode_extension_sdk::{
    builder::{ExtensionToolDefinition, manifest},
    extension::{
        CommandContext, CommandHandler, CompactContributions, CompactRetainedContext, Extension,
        ExtensionCall, ExtensionCapability, ExtensionCommandResult, ExtensionError,
        ExtensionManifest, PreCompactContext, PreCompactHandler, PreCompactResult,
        PreToolUseContext, PreToolUseHandler, PreToolUseResult, PreparedProviderContribution,
        PreparedProviderEffect, ProviderContext, ProviderContributionHandler,
        ProviderContributionId, ProviderSettlementContext, Registrar, SlashCommand,
        StatusItemUpdatePayload, ToolContext, ToolHandler, ToolPlanContext,
    },
    llm::LlmMessage,
    permission::ApprovalMode,
    tool::{HostResource, ToolPlan, ToolPromptMetadata, ToolPromptTag, ToolResult, tool_metadata},
};
use serde_json::json;

use crate::mode::{
    catalog::{ModeCatalog, ModeId, builtin_catalog},
    tools::{
        ModeTransitionSource, SWITCH_MODE_TOOL_NAME, UPSERT_PLAN_TOOL_NAME, apply_mode_transition,
        handle_switch_mode, handle_upsert_plan, switch_mode_tool_definition,
        upsert_plan_tool_definition,
    },
};

pub fn extension() -> Arc<dyn Extension> {
    Arc::new(ModeExtension {
        catalog: Arc::new(builtin_catalog()),
    })
}

struct ModeExtension {
    catalog: Arc<ModeCatalog>,
}

#[async_trait::async_trait]
impl Extension for ModeExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest("astrcode-mode")
            .version(env!("CARGO_PKG_VERSION"))
            .description("Agent running mode switching extension (code / plan)")
            .capability(ExtensionCapability::ProviderRequest)
            .capability(ExtensionCapability::SessionHistory)
            .capability(ExtensionCapability::ToolIntercept)
            .build()
    }

    fn register(&self, reg: &mut Registrar) {
        let catalog = self.catalog.clone();
        let tool_prompt = mode_tool_prompt();
        reg.tool(
            ExtensionToolDefinition::from_definition(switch_mode_tool_definition())
                .with_prompt(tool_prompt.clone()),
            Arc::new(ModeToolHandler {
                catalog: Arc::clone(&catalog),
            }),
        );
        reg.tool(
            ExtensionToolDefinition::from_definition(upsert_plan_tool_definition())
                .with_prompt(tool_prompt),
            Arc::new(ModeToolHandler {
                catalog: Arc::clone(&catalog),
            }),
        );
        reg.on_pre_tool_use(
            100,
            Arc::new(ModePreToolUseHandler {
                catalog: Arc::clone(&catalog),
            }),
        );
        reg.on_provider_contribution(50, Arc::new(ModeProviderHandler));
        reg.on_pre_compact(100, Arc::new(ModePreCompactHandler));
        // 注册快捷键：Shift+Tab 切换模式
        reg.keybinding(astrcode_extension_sdk::extension::Keybinding {
            key: "shift+tab".into(),
            command: "mode".into(),
            arguments: String::new(),
            description: "Toggle plan/code mode".into(),
        });
        // 注册状态栏项：显示当前模式
        reg.status_item(astrcode_extension_sdk::extension::StatusItem {
            id: "mode".into(),
            text: "code".into(),
            priority: 0,
            tooltip: Some("Current working mode (Shift+Tab to toggle)".into()),
        });
        // 注册 /mode 斜杠命令
        reg.command(
            SlashCommand {
                name: "mode".into(),
                description: "Toggle or set working mode (plan/code). Shift+Tab to toggle.".into(),
                args_schema: None,
                requires_idle: false,
                argument_completions: false,
                priority: 0,
                availability: astrcode_extension_sdk::extension::CommandAvailability::AllTransports,
                execution: astrcode_extension_sdk::extension::CommandExecution::Extension,
            },
            Arc::new(ModeSlashCommandHandler {
                catalog: Arc::clone(&catalog),
            }),
        );
    }
}

struct ModeToolHandler {
    catalog: Arc<ModeCatalog>,
}

#[async_trait::async_trait]
impl ToolHandler for ModeToolHandler {
    async fn plan(&self, _ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        Ok(ToolPlan::host(HostResource::Session))
    }

    async fn execute(
        &self,
        ctx: ToolContext,
    ) -> Result<astrcode_extension_sdk::tool::ToolExecutionResult, ExtensionError> {
        let extension_data_dir = ctx.paths().require_session_data_dir()?;
        let mode_root = store::mode_dir_from_base(extension_data_dir);
        let plan_dir = store::plan_dir_from_base(extension_data_dir);
        let tool_name = ctx.tool_name();

        let result = match tool_name {
            SWITCH_MODE_TOOL_NAME => {
                handle_switch_mode(ctx.arguments()?, &mode_root, &plan_dir, &self.catalog).await
            },
            UPSERT_PLAN_TOOL_NAME => {
                handle_upsert_plan(ctx.arguments()?, &mode_root, &plan_dir).await
            },
            _ => return Err(ExtensionError::NotFound(tool_name.into())),
        };

        match result {
            Ok(result) => Ok(result.into()),
            Err(error) => {
                let metadata = tool_metadata([("error", json!(&error))]);
                Ok(ToolResult::text(error, true, metadata).into())
            },
        }
    }
}

struct ModePreToolUseHandler {
    catalog: Arc<ModeCatalog>,
}

#[async_trait::async_trait]
impl PreToolUseHandler for ModePreToolUseHandler {
    async fn handle(&self, ctx: PreToolUseContext) -> Result<PreToolUseResult, ExtensionError> {
        if ctx.approval_mode() == ApprovalMode::Yolo {
            return Ok(PreToolUseResult::Allow);
        }

        let base = ctx.paths().require_session_data_dir()?;
        let mode_root = store::mode_dir_from_base(base);
        let state = store::load_mode_state(&mode_root)
            .await
            .map_err(ExtensionError::Internal)?;
        let mode_id = ModeId::from_raw(&state.current_mode);
        let Some(spec) = self.catalog.get(&mode_id) else {
            return Ok(PreToolUseResult::Allow);
        };

        if spec.restricted_tools.contains(ctx.tool_name()) {
            return Ok(PreToolUseResult::Block {
                reason: format!(
                    "Tool '{}' is not available in {} mode",
                    ctx.tool_name(),
                    spec.name
                ),
            });
        }

        Ok(PreToolUseResult::Allow)
    }
}

struct ModeProviderHandler;

struct ModePreCompactHandler;

#[async_trait::async_trait]
impl PreCompactHandler for ModePreCompactHandler {
    async fn handle(&self, ctx: PreCompactContext) -> Result<PreCompactResult, ExtensionError> {
        let plan_dir = store::plan_dir_from_base(ctx.paths().require_session_data_dir()?);
        let Some(plan) = store::load_plan(&plan_dir).map_err(ExtensionError::Internal)? else {
            return Ok(PreCompactResult::Allow);
        };
        Ok(PreCompactResult::Contributions(CompactContributions {
            instructions: Vec::new(),
            retained_context: vec![CompactRetainedContext::Note {
                title: "Session Plan".into(),
                body: plan,
            }],
        }))
    }
}

/// /mode 斜杠命令处理器：切换或设置当前模式。
struct ModeSlashCommandHandler {
    catalog: Arc<ModeCatalog>,
}

#[async_trait::async_trait]
impl CommandHandler for ModeSlashCommandHandler {
    async fn execute(&self, ctx: CommandContext) -> Result<ExtensionCommandResult, ExtensionError> {
        let extension_data_dir = ctx.paths().require_session_data_dir()?;
        let mode_root = store::mode_dir_from_base(extension_data_dir);
        execute_mode_command(ctx.argument(), &mode_root, &self.catalog).await
    }
}

async fn execute_mode_command(
    argument: &str,
    mode_root: &Path,
    catalog: &ModeCatalog,
) -> Result<ExtensionCommandResult, ExtensionError> {
    let trimmed = argument.trim();
    if !trimmed.is_empty() && catalog.get(&ModeId::from_raw(trimmed)).is_none() {
        return Ok(ExtensionCommandResult::display(
            format!("Unknown mode '{trimmed}'. Available: code, plan"),
            true,
        ));
    }

    let trimmed_owned = trimmed.to_owned();
    let catalog = catalog.clone();
    let (switched, target_mode) = store::update_mode_state(mode_root, move |state| {
        let target_id = if trimmed_owned.is_empty() {
            // 切换：code → plan, plan → code
            if state.current_mode == "plan" {
                ModeId::code()
            } else {
                ModeId::plan()
            }
        } else {
            ModeId::from_raw(&trimmed_owned)
        };
        let changed = apply_mode_transition(
            state,
            &catalog,
            &target_id,
            ModeTransitionSource::SlashCommand,
        )?;
        Ok((changed, (changed, target_id.to_string())))
    })
    .await
    .map_err(ExtensionError::Internal)?;

    let message = if switched {
        format!("Switched to {target_mode} mode")
    } else {
        format!("Already in {target_mode} mode")
    };
    Ok(ExtensionCommandResult::display_with_status(
        message,
        false,
        StatusItemUpdatePayload {
            id: "mode".into(),
            text: target_mode,
        },
    ))
}

#[async_trait::async_trait]
impl ProviderContributionHandler for ModeProviderHandler {
    async fn prepare(
        &self,
        ctx: ProviderContext,
    ) -> Result<Option<PreparedProviderContribution>, ExtensionError> {
        let base = ctx.paths().require_session_data_dir()?;
        let mode_root = store::mode_dir_from_base(base);
        let state = store::load_mode_state(&mode_root)
            .await
            .map_err(ExtensionError::Internal)?;

        if let Some(pending) = state.pending_transition {
            return Ok(Some(PreparedProviderContribution::new(
                ProviderContributionId::new(pending.id),
                PreparedProviderEffect::AppendMessages(vec![LlmMessage::user(pending.context)]),
            )));
        }

        Ok(None)
    }

    async fn acknowledge(&self, ctx: ProviderSettlementContext) -> Result<(), ExtensionError> {
        let base = ctx.paths().require_session_data_dir()?;
        let mode_root = store::mode_dir_from_base(base);
        store::acknowledge_mode_transition(&mode_root, ctx.contribution_id().as_str())
            .await
            .map_err(ExtensionError::Internal)
    }
}

fn mode_tool_prompt() -> ToolPromptMetadata {
    ToolPromptMetadata::new(String::new()).prompt_tag(ToolPromptTag::Planning)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn test_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir()
            .join("astrcode-mode-command-tests")
            .join(name);
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    #[tokio::test]
    async fn slash_command_records_pending_transitions_and_resets_user_initiated_on_exit() {
        let root = test_root("slash-transitions");
        let mode_root = root.join("mode");
        let plan_dir = root.join("plan");
        let catalog = builtin_catalog();

        execute_mode_command("", &mode_root, &catalog)
            .await
            .unwrap();
        let entered = store::load_mode_state(&mode_root).await.unwrap();
        assert_eq!(entered.current_mode, "plan");
        assert_eq!(entered.previous_mode.as_deref(), Some("code"));
        assert!(entered.user_initiated);
        assert_eq!(
            entered
                .pending_transition
                .as_ref()
                .map(|pending| pending.context.as_str()),
            Some(prompts::plan_entry_prompt().trim())
        );

        // User slash command / Shift+Tab toggle back to code injects exit prompt and clears flag.
        execute_mode_command("code", &mode_root, &catalog)
            .await
            .unwrap();
        let exited = store::load_mode_state(&mode_root).await.unwrap();
        assert_eq!(exited.current_mode, "code");
        assert_eq!(exited.previous_mode.as_deref(), Some("plan"));
        assert!(!exited.user_initiated);
        assert!(
            exited
                .pending_transition
                .as_ref()
                .is_some_and(|pending| pending.context.contains("exited plan mode"))
        );

        // Entering `/mode plan` then letting `switchMode` exit injects approval-gated prompt and
        // resets `user_initiated`.
        execute_mode_command("plan", &mode_root, &catalog)
            .await
            .unwrap();
        store::save_plan(&plan_dir, "# Plan\n\n## Goal\nShip fix.\n").unwrap();
        let tool_exit = handle_switch_mode(
            serde_json::from_value(json!({ "mode": "code" })).unwrap(),
            &mode_root,
            &plan_dir,
            &catalog,
        )
        .await
        .unwrap();
        assert!(!tool_exit.is_error);
        let after_tool_exit = store::load_mode_state(&mode_root).await.unwrap();
        assert_eq!(after_tool_exit.current_mode, "code");
        assert_eq!(after_tool_exit.previous_mode.as_deref(), Some("plan"));
        assert!(!after_tool_exit.user_initiated);
        assert_eq!(
            after_tool_exit
                .pending_transition
                .as_ref()
                .map(|pending| pending.context.as_str()),
            Some(prompts::plan_exit_prompt().trim())
        );
    }
}
