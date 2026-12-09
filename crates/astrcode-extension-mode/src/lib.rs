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
        ExtensionHttpHandler, ExtensionHttpMethod, ExtensionHttpResponse, ExtensionHttpRoute,
        ExtensionManifest, HttpContext, PreCompactContext, PreCompactHandler, PreCompactResult,
        PreToolUseContext, PreToolUseHandler, PreToolUseResult, PreparedProviderContribution,
        PreparedProviderEffect, ProviderContext, ProviderContributionHandler,
        ProviderContributionId, ProviderSettlementContext, Registrar, SlashCommand,
        StatusItemUpdatePayload, ToolContext, ToolHandler, ToolPlanContext, WorkbenchPlacement,
        WorkbenchView,
    },
    llm::LlmMessage,
    permission::ApprovalMode,
    tool::{HostResource, ToolPlan, ToolPromptMetadata, ToolPromptTag, ToolResult, tool_metadata},
};
use serde_json::json;

use crate::{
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
            .capability(ExtensionCapability::AuthenticatedHttp)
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
            },
            Arc::new(ModeSlashCommandHandler {
                catalog: Arc::clone(&catalog),
            }),
        );
        // 向右侧工作区 Dock 贡献当前会话的 Implementation Plan 视图。
        reg.workbench_view(
            WorkbenchView::render_spec("plan", "Implementation Plan", "/plan")
                .icon("file-text")
                .order(10)
                .placement(WorkbenchPlacement::DockTab),
        );
        reg.http_route(
            ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/plan"),
            Arc::new(ModePlanHttpHandler),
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
    let (_, target_mode) = store::update_mode_state(mode_root, move |state| {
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

    Ok(ExtensionCommandResult::display_with_status(
        String::new(),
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

struct ModePlanHttpHandler;

#[async_trait::async_trait]
impl ExtensionHttpHandler for ModePlanHttpHandler {
    async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        let Ok(base) = ctx.paths().session_data_dir() else {
            return Ok(ExtensionHttpResponse::json(
                200,
                build_plan_render_spec(None, None),
            ));
        };
        let mode_root = store::mode_dir_from_base(base);
        let plan_dir = store::plan_dir_from_base(base);
        let state = store::load_mode_state(&mode_root)
            .await
            .map_err(ExtensionError::Internal)?;
        let plan = store::load_plan(&plan_dir).map_err(ExtensionError::Internal)?;
        Ok(ExtensionHttpResponse::json(
            200,
            build_plan_render_spec(Some(&state), plan.as_deref()),
        ))
    }
}

fn count_plan_checklist_items(markdown: &str) -> (usize, usize) {
    let mut done = 0usize;
    let mut total = 0usize;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        let rest = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "));
        let Some(rest) = rest else {
            continue;
        };
        if rest.starts_with("[x] ") || rest.starts_with("[X] ") {
            done += 1;
            total += 1;
        } else if rest.starts_with("[ ] ") {
            total += 1;
        }
    }
    (done, total)
}

fn build_plan_render_spec(
    state: Option<&store::ModeState>,
    plan: Option<&str>,
) -> serde_json::Value {
    let Some(state) = state else {
        return json!({
            "type": "box",
            "title": "Implementation Plan",
            "children": [
                {
                    "type": "text",
                    "tone": "muted",
                    "text": "当前未绑定活动会话。请先选择一个会话，再打开 Implementation Plan。"
                }
            ]
        });
    };

    let mode_tone = if state.current_mode == "plan" {
        "accent"
    } else {
        "muted"
    };
    let trimmed_plan = plan.map(str::trim).filter(|text| !text.is_empty());
    let mut entries = vec![
        json!({ "key": "当前模式", "value": state.current_mode, "tone": mode_tone }),
        json!({
            "key": "计划状态",
            "value": if trimmed_plan.is_some() { "已生成" } else { "未创建" },
            "tone": if trimmed_plan.is_some() { "success" } else { "muted" }
        }),
    ];

    let mut children = Vec::new();
    if let Some(plan_text) = trimmed_plan {
        let (done, total) = count_plan_checklist_items(plan_text);
        if total > 0 {
            entries.push(json!({
                "key": "清单进度",
                "value": format!("{done}/{total}"),
                "tone": if done == total { "success" } else { "accent" }
            }));
        }
        children.push(json!({
            "type": "key_value",
            "entries": entries
        }));
        if total > 0 {
            children.push(json!({
                "type": "progress",
                "label": "计划执行进度",
                "status": format!("{done}/{total}"),
                "value": (done as f64) / (total as f64),
                "tone": if done == total { "success" } else { "accent" }
            }));
        }
        children.push(json!({
            "type": "markdown",
            "text": plan_text
        }));
    } else {
        children.push(json!({
            "type": "key_value",
            "entries": entries
        }));
        children.push(json!({
            "type": "markdown",
            "text": "当前会话尚未生成实现计划。\n\n- 按 `Shift+Tab` 或输入 `/mode plan` 切换到 **Plan 模式**；\n- Agent 调用 `upsertSessionPlan` 后，计划正文会实时同步到此面板，文中引用的文件路径可直接点击在右侧编辑器中打开。"
        }));
    }

    json!({
        "type": "box",
        "title": "Implementation Plan",
        "children": children
    })
}

fn mode_tool_prompt() -> ToolPromptMetadata {
    ToolPromptMetadata::new(String::new()).prompt_tag(ToolPromptTag::Planning)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn slash_command_records_pending_transitions_and_resets_user_initiated_on_exit() {
        let dir = tempfile::tempdir().unwrap();
        let mode_root = dir.path().join("mode");
        let plan_dir = dir.path().join("plan");
        let catalog = builtin_catalog();

        let toggled = execute_mode_command("", &mode_root, &catalog)
            .await
            .unwrap();
        match toggled {
            ExtensionCommandResult::Display {
                content,
                is_error,
                status_update,
            } => {
                assert!(content.is_empty());
                assert!(!is_error);
                assert_eq!(
                    status_update.map(|u| (u.id, u.text)),
                    Some(("mode".to_string(), "plan".to_string()))
                );
            },
            other => panic!("expected status-only display result, got {other:?}"),
        }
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

    #[test]
    fn plan_render_spec_reflects_empty_and_populated_checklist_states() {
        let mut state = store::ModeState::initial();
        let empty = build_plan_render_spec(Some(&state), None);
        assert_eq!(empty["type"], "box");
        assert_eq!(empty["title"], "Implementation Plan");
        assert_eq!(empty["children"][0]["entries"][1]["value"], "未创建");

        state.current_mode = "plan".into();
        let plan_md = "# Upgrade Workbench\n\n- [x] Fix split scrollbar\n- [ ] Add Side Question\n";
        let populated = build_plan_render_spec(Some(&state), Some(plan_md));
        assert_eq!(populated["children"][0]["entries"][0]["value"], "plan");
        assert_eq!(populated["children"][0]["entries"][2]["value"], "1/2");
        assert_eq!(populated["children"][1]["type"], "progress");
        assert_eq!(populated["children"][2]["type"], "markdown");
        assert_eq!(populated["children"][2]["text"], plan_md.trim());
    }
}
