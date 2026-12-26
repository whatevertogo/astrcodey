//! astrcode-extension-agent-tools — 子 Agent 委派与协作。
//!
//! 注册的工具：
//! - `agent`: 派生子 Agent 执行委派任务

mod agent;
mod schema;
mod worktree;

use std::{collections::HashMap, sync::Arc};

use astrcode_extension_sdk::{
    builder::{ExtensionToolDefinition, manifest},
    discovery::DiscoveryCache,
    extension::{
        CompactContributions, CompactRetainedContext, Extension, ExtensionCall,
        ExtensionCapability, ExtensionError, ExtensionManifest, PreCompactContext,
        PreCompactHandler, PreCompactResult, PromptBuildContext, PromptBuildHandler,
        PromptContributions, PromptSection, Registrar, ToolContext, ToolHandler, ToolPlanContext,
        prompt_anchors,
    },
    llm::{LlmContent, LlmMessage, LlmRole},
    tool::{
        HostResource, ToolDefinition, ToolExecutionPolicy, ToolOrigin, ToolPlan,
        ToolPromptMetadata, ToolPromptTag, ToolResult, tool_metadata,
    },
    wire::session::{
        HostCreateSessionRequest, HostRecycleSessionRequest, HostSubmitTurnOutput,
        HostSubmitTurnRequest, SessionToolSelectionDto,
    },
};
use serde::Deserialize;
use serde_json::json;

// ─── 扩展入口 ──────────────────────────────────────────────────────────

/// 返回内置 Agent 工具扩展。
pub fn extension() -> std::sync::Arc<dyn Extension> {
    std::sync::Arc::new(AgentToolsExtension)
}

struct AgentToolsExtension;

#[async_trait::async_trait]
impl Extension for AgentToolsExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest("astrcode-agent-tools")
            .version(env!("CARGO_PKG_VERSION"))
            .description("Subagent delegation extension")
            .capability(ExtensionCapability::SessionControl)
            .capability(ExtensionCapability::SessionHistory)
            .capability(ExtensionCapability::ProcessSpawn)
            .build()
    }

    fn register(&self, reg: &mut Registrar) {
        let shared = Arc::new(AgentShared::new());
        reg.tool(
            ExtensionToolDefinition::from_definition(agent_tool_definition())
                .with_execution_policy(ToolExecutionPolicy::PARALLEL)
                .with_prompt(agent_tool_prompt()),
            Arc::new(AgentToolHandler {
                shared: shared.clone(),
            }),
        );
        reg.on_prompt_build(0, Arc::new(AgentPromptBuildHandler { shared }));
        reg.on_pre_compact(0, Arc::new(AgentPreCompactHandler));
    }
}

// ─── Agent 发现缓存 ────────────────────────────────────────────────────

/// Agent 发现结果缓存，按 working_dir 缓存。
struct AgentShared {
    cache: DiscoveryCache<Vec<agent::AgentConfig>>,
}

impl AgentShared {
    fn new() -> Self {
        Self {
            cache: DiscoveryCache::new(),
        }
    }

    async fn get_or_discover(
        self: &Arc<Self>,
        working_dir: Option<String>,
    ) -> Result<Vec<agent::AgentConfig>, ExtensionError> {
        let shared = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            shared
                .cache
                .get_or_discover(working_dir.as_deref().unwrap_or(""), || {
                    agent::discover_agents(working_dir.as_deref())
                })
        })
        .await
        .map_err(|error| ExtensionError::Internal(format!("agent discovery task failed: {error}")))
    }
}

// ─── agent 工具 ────────────────────────────────────────────────────────
//
// 定义 → 参数 → 构建逻辑 → 渲染 → Handler，自上而下阅读即可理解完整流程。

const AGENT_TOOL_DESCRIPTION: &str =
    "Launch a specialized subagent. Types: [Agents].\n\nWhen NOT to use:\n- Simple or needle \
     tasks; known path → `read`; symbol/pattern → `grep`/`glob`; few direct tool calls \
     enough\n\nTips:\n- One focused subtask per call; pass the objective, scope, constraints, \
     acceptance criteria, and known anchors — do not copy the parent transcript\n- Multiple \
     agents can run concurrently; call `agent` multiple times in one turn for parallel \
     execution\n- `forkContext` (default false): inherit the parent's completed conversation \
     prefix (shares provider KV cache) for deep follow-up without re-reading context\n- \
     `isolation`: set to `\"worktree\"` to run a write-capable subagent in its own detached Git \
     worktree so parallel edits cannot collide (requires `waitForResult=true`)\n- `outputSchema`: \
     optional JSON Schema string for validated JSON output from synchronous subagents\n- \
     `waitForResult` (default true): when false, the agent runs in the background and completion \
     arrives as `<background-agent-notification>` with `<output>` in a later turn (do not poll or \
     re-run the task)";

const AGENT_TOOL_NAME: &str = "agent";

fn agent_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: AGENT_TOOL_NAME.into(),
        description: AGENT_TOOL_DESCRIPTION.into(),
        parameters: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "description": {
                    "type": "string",
                    "description": "3-5 word task summary."
                },
                "prompt": {
                    "type": "string",
                    "description": "Focused task packet: objective, scope, constraints, acceptance criteria, and known file/symbol anchors. Omit parent transcript and already-visible generic instructions."
                },
                "subagentType": {
                    "type": "string",
                    "description": "Agent name from [Agents] section."
                },
                "model": {
                    "type": "string",
                    "description": "Optional model override ('profile/model' or unambiguous model id). Omit to inherit the parent session model."
                },
                "waitForResult": {
                    "type": "boolean",
                    "default": true,
                    "description": "true: block until done. false: run in background, continue immediately."
                },
                "forkContext": {
                    "type": "boolean",
                    "default": false,
                    "description": "true: inherit the parent's completed conversation prefix (shares provider KV cache)."
                },
                "isolation": {
                    "type": "string",
                    "enum": ["none", "worktree"],
                    "description": "Optional workspace isolation: 'worktree' creates an isolated detached Git worktree for this subagent (requires waitForResult=true)."
                },
                "outputSchema": {
                    "type": "string",
                    "description": "Optional JSON-encoded JSON Schema object; validates the subagent's final JSON response (requires waitForResult=true)."
                }
            },
            "required": ["prompt", "description"]
        }),
        strict: true,
        origin: ToolOrigin::Bundled,
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AgentIsolation {
    #[default]
    None,
    Worktree,
}

/// LLM tool call 参数类型。
///
/// JSON schema 定义了 LLM 的调用契约，因此 `rename_all = "camelCase"` 是合理的。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentArgs {
    prompt: String,
    description: String,
    subagent_type: Option<String>,
    model: Option<String>,
    #[serde(default = "default_wait_for_result")]
    wait_for_result: bool,
    #[serde(default)]
    fork_context: bool,
    #[serde(default)]
    isolation: AgentIsolation,
    #[serde(default)]
    output_schema: Option<serde_json::Value>,
}

const fn default_wait_for_result() -> bool {
    true
}

struct AgentToolHandler {
    shared: Arc<AgentShared>,
}

#[async_trait::async_trait]
impl ToolHandler for AgentToolHandler {
    async fn plan(&self, ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        let uses_worktree = ctx
            .raw_arguments()
            .get("isolation")
            .and_then(serde_json::Value::as_str)
            == Some("worktree");
        if uses_worktree {
            Ok(ToolPlan::new([
                astrcode_extension_sdk::tool::ResourceAccess::Host(HostResource::Session),
                astrcode_extension_sdk::tool::ResourceAccess::Host(HostResource::Process),
            ]))
        } else {
            Ok(ToolPlan::host(HostResource::Session))
        }
    }

    async fn execute(
        &self,
        ctx: ToolContext,
    ) -> Result<astrcode_extension_sdk::tool::ToolExecutionResult, ExtensionError> {
        if ctx.tool_name() != AGENT_TOOL_NAME {
            return Err(ExtensionError::NotFound(ctx.tool_name().into()));
        }

        let working_dir = ctx.working_dir().to_string_lossy().into_owned();
        let args: AgentArgs = ctx.arguments()?;

        if args.isolation == AgentIsolation::Worktree && !args.wait_for_result {
            return Err(ExtensionError::invalid_input(
                "isolation='worktree' requires waitForResult=true",
                Some(
                    "set waitForResult=true when using worktree isolation so the worktree can be \
                     inspected and cleaned up on completion"
                        .into(),
                ),
            ));
        }

        let parsed_output_schema = match &args.output_schema {
            Some(raw) => {
                if !args.wait_for_result {
                    return Err(ExtensionError::invalid_input(
                        "outputSchema requires waitForResult=true",
                        Some(
                            "set waitForResult=true when requesting schema-validated structured \
                             output"
                                .into(),
                        ),
                    ));
                }
                Some(schema::parse_output_schema(raw).map_err(|message| {
                    ExtensionError::invalid_input(
                        message,
                        Some("pass a valid JSON Schema object encoded as a JSON string".into()),
                    )
                })?)
            },
            None => None,
        };

        let agents = self
            .shared
            .get_or_discover(Some(working_dir.clone()))
            .await?;
        let requested_type = args
            .subagent_type
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                ExtensionError::invalid_input(
                    format!(
                        "subagentType is required.\n\n{}",
                        format_agents_for_model(&agents)
                    ),
                    Some("pass one of the available agent names from [Agents]".into()),
                )
            })?;
        let matched = agents
            .iter()
            .find(|a| a.name == requested_type || a.id == requested_type)
            .ok_or_else(|| {
                ExtensionError::invalid_input(
                    format!(
                        "agent '{requested_type}' not found.\n\n{}",
                        format_agents_for_model(&agents)
                    ),
                    Some("pick a valid agent name from [Agents]".into()),
                )
            })?;

        let model_preference = args
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let model_label = model_preference
            .as_deref()
            .or_else(|| ctx.model_id())
            .unwrap_or("inherit")
            .to_owned();

        // 可选 Git worktree 隔离。
        let active_worktree = if args.isolation == AgentIsolation::Worktree {
            Some(worktree::SubagentWorktree::create(&ctx).await?)
        } else {
            None
        };
        let child_working_dir = active_worktree
            .as_ref()
            .map(|wt| wt.path().to_owned())
            .unwrap_or_else(|| working_dir.clone());

        let role_prompt = enhance_agent_prompt(&matched.body, &child_working_dir);
        let preserves_parent_cache =
            args.fork_context && active_worktree.is_none() && model_preference.is_none();
        let repair_model_preference = model_preference.clone();

        let mut user_prompt = if preserves_parent_cache {
            // 保持父会话 frozen system prompt 字节完全一致以命中 KV cache，
            // 将子 agent 角色规范放到首个 user turn 尾部。
            format!(
                "<subagent-role name=\"{}\">\n{role_prompt}\n</subagent-role>\n\n{}",
                matched.name, args.prompt
            )
        } else {
            args.prompt
        };
        if let Some(schema) = &parsed_output_schema {
            user_prompt = schema::append_output_schema_instructions(&user_prompt, schema);
        }

        let session_control = ctx.host().session_control()?;

        // 1. 创建子会话
        let handle = match session_control
            .create_child(HostCreateSessionRequest {
                name: matched.name.clone(),
                system_prompt: (!preserves_parent_cache).then_some(role_prompt),
                model_preference,
                tool_selection: matched
                    .tool_selection
                    .clone()
                    .map(astrcode_extension_sdk::session::tool_selection_to_dto),
                ephemeral: true,
                fork_context: args.fork_context,
                working_dir: active_worktree.as_ref().map(|wt| wt.path().to_owned()),
            })
            .await
        {
            Ok(handle) => handle,
            Err(error) => {
                if let Some(wt) = &active_worktree {
                    wt.cleanup_best_effort(&ctx).await;
                }
                return Err(error.into());
            },
        };

        // 2. 提交 turn
        let submit = session_control
            .submit_turn(HostSubmitTurnRequest {
                target_session_id: handle.session_id.clone(),
                user_prompt,
                wait_for_result: args.wait_for_result,
                notify_parent_on_complete: if args.wait_for_result {
                    None
                } else {
                    Some(format!(
                        "Background agent \"{}\" completed",
                        args.description.trim()
                    ))
                },
                recycle_on_complete: !args.wait_for_result,
            })
            .await;
        if let Err(ref e) = submit {
            recycle_best_effort(
                &session_control,
                &handle.session_id,
                &format!("after submit_turn error: {e}"),
            )
            .await;
            if let Some(wt) = &active_worktree {
                wt.cleanup_best_effort(&ctx).await;
            }
        }
        let result = submit?;

        // 3. 构造 ToolResult
        let mut metadata = tool_metadata([
            ("child_session_id", serde_json::json!(handle.session_id)),
            ("agent_name", serde_json::json!(matched.name)),
            ("model", serde_json::json!(model_label)),
            ("wait_for_result", serde_json::json!(args.wait_for_result)),
            ("fork_context", serde_json::json!(args.fork_context)),
        ]);

        match result {
            HostSubmitTurnOutput::Completed { mut content, .. } => {
                // 同步路径：主子 turn 完成后立即回收 ephemeral 子 session（单次子会话完成后
                // link 已处于 Completed 状态，不可再次 submit_turn）。
                recycle_best_effort(
                    &session_control,
                    &handle.session_id,
                    "ephemeral child session",
                )
                .await;

                let schema_validation_error = if let Some(schema) = &parsed_output_schema {
                    validate_or_repair_structured_output(
                        &session_control,
                        &matched.name,
                        repair_model_preference,
                        schema,
                        &mut content,
                        &mut metadata,
                    )
                    .await
                } else {
                    None
                };

                let worktree_finalize_error = if let Some(wt) = active_worktree {
                    finalize_worktree(wt, &ctx, &mut content, &mut metadata).await
                } else {
                    None
                };

                if let Some(error) = schema_validation_error {
                    metadata.insert("schema_validation_error".into(), serde_json::json!(error));
                    let mut result = ToolResult::success(format!(
                        "outputSchema validation failed after retry ({error}). Raw subagent \
                         response:\n\n{content}"
                    ))
                    .with_metadata(metadata);
                    result.is_error = true;
                    result.error = Some(error);
                    return Ok(result.into());
                }

                if let Some(error) = worktree_finalize_error {
                    let mut result = ToolResult::success(content).with_metadata(metadata);
                    result.is_error = true;
                    result.error = Some(error);
                    return Ok(result.into());
                }

                Ok(ToolResult::success(content).with_metadata(metadata).into())
            },
            HostSubmitTurnOutput::Backgrounded {
                task_id,
                session_id,
            } => {
                metadata.insert("backgrounded".into(), serde_json::json!(true));
                metadata.insert("task_id".into(), serde_json::json!(task_id));
                let worktree_line = match &active_worktree {
                    Some(wt) => {
                        metadata.insert("worktree_path".into(), serde_json::json!(wt.path()));
                        format!("\nworktree_path: {}", wt.path())
                    },
                    None => String::new(),
                };
                Ok(ToolResult::success(format!(
                    "task_id: {task_id}\nstatus: running\nchild_session_id: \
                     {session_id}{worktree_line}\nautomatic_notification: true\n\ndescription: \
                     {}\n\nnext_step: Completion arrives automatically in a later turn as \
                     `<background-agent-notification>` with `<output>` — do not poll or re-run \
                     the task.",
                    args.description.trim()
                ))
                .with_metadata(metadata)
                .into())
            },
        }
    }
}


// ─── Agent Execute 辅助 ───────────────────────────────────────────────

async fn recycle_best_effort(
    session_control: &astrcode_extension_sdk::host::SessionControlClient,
    session_id: &str,
    context: &str,
) {
    if let Err(error) = session_control
        .recycle(HostRecycleSessionRequest::new(session_id))
        .await
    {
        tracing::warn!(
            child_session_id = %session_id,
            %error,
            "failed to recycle {context}"
        );
    }
}

async fn validate_or_repair_structured_output(
    session_control: &astrcode_extension_sdk::host::SessionControlClient,
    agent_name: &str,
    repair_model_preference: Option<String>,
    schema: &serde_json::Value,
    content: &mut String,
    metadata: &mut std::collections::BTreeMap<String, serde_json::Value>,
) -> Option<String> {
    let first_error = match schema::extract_and_validate_json(content, schema) {
        Ok(valid) => {
            metadata.insert("structured_output".into(), valid);
            return None;
        },
        Err(error) => error,
    };

    let repair_prompt = schema::build_repair_prompt(content, &first_error, schema);
    // 派生一次性无工具修复子会话，保持单次子会话状态机不变式。
    let repair_handle = match session_control
        .create_child(HostCreateSessionRequest {
            name: format!("{agent_name}-schema-repair"),
            system_prompt: Some(
                "You reformat a previous assistant response into strict JSON matching the \
                 provided JSON Schema. Return ONLY valid JSON without prose or commentary."
                    .to_owned(),
            ),
            model_preference: repair_model_preference,
            tool_selection: Some(SessionToolSelectionDto::no_tools()),
            ephemeral: true,
            fork_context: false,
            working_dir: None,
        })
        .await
    {
        Ok(handle) => handle,
        Err(error) => {
            tracing::warn!(%error, "failed to create schema-repair child session");
            return Some(first_error);
        },
    };

    let repair_result = session_control
        .submit_turn(HostSubmitTurnRequest {
            target_session_id: repair_handle.session_id.clone(),
            user_prompt: repair_prompt,
            wait_for_result: true,
            notify_parent_on_complete: None,
            recycle_on_complete: false,
        })
        .await;
    recycle_best_effort(
        session_control,
        &repair_handle.session_id,
        "schema-repair child session",
    )
    .await;

    match repair_result {
        Ok(HostSubmitTurnOutput::Completed {
            content: repaired, ..
        }) => {
            let outcome = schema::extract_and_validate_json(&repaired, schema);
            *content = repaired;
            match outcome {
                Ok(valid) => {
                    metadata.insert("structured_output".into(), valid);
                    None
                },
                Err(second_error) => Some(second_error),
            }
        },
        Ok(HostSubmitTurnOutput::Backgrounded { .. }) => Some(first_error),
        Err(error) => {
            tracing::warn!(
                child_session_id = %repair_handle.session_id,
                %error,
                "schema-repair turn failed"
            );
            Some(first_error)
        },
    }
}

async fn finalize_worktree(
    wt: worktree::SubagentWorktree,
    ctx: &ToolContext,
    content: &mut String,
    metadata: &mut std::collections::BTreeMap<String, serde_json::Value>,
) -> Option<String> {
    let wt_path = wt.path().to_owned();
    match wt.finalize(ctx).await {
        Ok(outcome) => {
            metadata.insert("worktree_path".into(), serde_json::json!(outcome.path));
            metadata.insert(
                "worktree_removed_clean".into(),
                serde_json::json!(outcome.removed_clean),
            );
            if !outcome.removed_clean {
                content.push_str(&format!(
                    "\n\n---\nWorktree retained with changes: {}\nStatus:\n{}",
                    outcome.path, outcome.status
                ));
                if !outcome.diff_stat.is_empty() {
                    content.push_str(&format!("\nDiff stat:\n{}", outcome.diff_stat));
                }
            }
            None
        },
        Err(error) => {
            let message = format!("failed to finalize git worktree `{wt_path}`: {error}");
            tracing::warn!(
                worktree_path = %wt_path,
                %error,
                "failed to finalize subagent git worktree"
            );
            metadata.insert("worktree_path".into(), serde_json::json!(wt_path));
            metadata.insert("worktree_removed_clean".into(), serde_json::json!(false));
            metadata.insert(
                "worktree_finalize_error".into(),
                serde_json::json!(&message),
            );
            content.push_str(&format!("\n\n---\nWorktree finalization error: {message}"));
            Some(message)
        },
    }
}

// ─── Prompt 贡献 ──────────────────────────────────────────────────────

struct AgentPromptBuildHandler {
    shared: Arc<AgentShared>,
}

struct AgentPreCompactHandler;

#[async_trait::async_trait]
impl PreCompactHandler for AgentPreCompactHandler {
    async fn handle(&self, ctx: PreCompactContext) -> Result<PreCompactResult, ExtensionError> {
        let Some(body) = agent_status(ctx.source_messages()) else {
            return Ok(PreCompactResult::Allow);
        };
        Ok(PreCompactResult::Contributions(CompactContributions {
            instructions: Vec::new(),
            retained_context: vec![CompactRetainedContext::Note {
                title: "Agent Task Status".into(),
                body,
            }],
        }))
    }
}

fn agent_status(messages: &[LlmMessage]) -> Option<String> {
    let mut descriptions = HashMap::new();
    let mut entries = Vec::new();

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
                    if name != AGENT_TOOL_NAME {
                        continue;
                    }
                    let description = arguments
                        .get("description")
                        .and_then(serde_json::Value::as_str)
                        .or_else(|| {
                            arguments
                                .get("subagentType")
                                .and_then(serde_json::Value::as_str)
                        })
                        .unwrap_or("agent task");
                    descriptions.insert(call_id.as_str(), description);
                }
            },
            LlmRole::Tool if message.name.as_deref() == Some(AGENT_TOOL_NAME) => {
                for content in &message.content {
                    let LlmContent::ToolResult {
                        tool_call_id,
                        content,
                        is_error,
                    } = content
                    else {
                        continue;
                    };
                    let description = descriptions
                        .get(tool_call_id.as_str())
                        .copied()
                        .unwrap_or("agent task");
                    let status = if *is_error {
                        "failed"
                    } else if content.lines().any(|line| line.trim() == "status: running") {
                        "running"
                    } else {
                        "completed"
                    };
                    let mut entry = format!("- {description}: {status}");
                    let excerpt = truncate_agent_result(content, 1_200);
                    if !excerpt.is_empty() {
                        entry.push('\n');
                        entry.push_str(&excerpt);
                    }
                    entries.push(entry);
                }
            },
            _ => {},
        }
    }

    let start = entries.len().saturating_sub(5);
    (!entries.is_empty()).then(|| entries[start..].join("\n\n"))
}

fn truncate_agent_result(content: &str, max_chars: usize) -> String {
    if content.chars().count() <= max_chars {
        return content.to_string();
    }
    let mut excerpt = content.chars().take(max_chars).collect::<String>();
    excerpt.push_str("\n\n[... agent result truncated]");
    excerpt
}

#[async_trait::async_trait]
impl PromptBuildHandler for AgentPromptBuildHandler {
    async fn handle(&self, ctx: PromptBuildContext) -> Result<PromptContributions, ExtensionError> {
        let working_dir = ctx.working_dir().to_string_lossy().into_owned();
        let agents = self.shared.get_or_discover(Some(working_dir)).await?;
        Ok(PromptContributions::from_section(
            PromptSection::new(prompt_anchors::AGENTS_ID, format_agents_for_model(&agents))
                .with_title("Agents")
                .with_order(prompt_anchors::ORDER_AGENTS),
        ))
    }
}

fn agent_tool_prompt() -> ToolPromptMetadata {
    ToolPromptMetadata::new(
        "Scale delegation to the work instead of forcing a fixed workflow:\n- Quick lookup or \
         edit needing only a few direct tool calls → work directly\n- One clear, non-trivial \
         subtask that benefits from isolation → use the matching single agent\n- Multiple \
         independent subtasks → use matching agents in parallel\n- Dependent subtasks → sequence \
         only the agents actually needed\n\nUse `explore` for missing codebase facts, `execute` \
         for a self-contained implementation after the main agent has decided the design and \
         acceptance criteria, and `reviewer` for independent verification when the change's risk \
         or scope warrants it. Agent types may be used independently or combined. The main agent \
         retains product, architecture, protocol, dependency, and scope decisions.",
    )
    .example(
        "Planned cross-module auth change with a known design → split independent, \
         non-overlapping implementation slices across `execute` agents; use `reviewer` after \
         implementation because the change is security-sensitive. For a small equivalent change, \
         work directly.",
    )
    .caveat("Unknown `subagentType` → pick from [Agents].")
    .caveat("Don't parallel `execute` on overlapping files.")
    .prompt_tag(ToolPromptTag::Collaboration)
}

// ─── 共享工具函数 ──────────────────────────────────────────────────────

/// 为子 agent 的 body 追加共享增强内容：环境信息 + 行为规范。
fn enhance_agent_prompt(agent_body: &str, working_dir: &str) -> String {
    let os = std::env::consts::OS;
    let shell = astrcode_extension_sdk::shell::resolve_shell().name;
    format!(
        "{}\n\n---\n\nHandoff contract:\n- Return a decision packet, not a work diary. Put the \
         conclusion first and keep the whole response within about 600 tokens unless correctness \
         requires more.\n- Include only task-relevant conclusions, supporting evidence, completed \
         work, validation status, and unresolved risks.\n- Omit the repeated task, routine \
         searches, generic praise, and code excerpts unless exact text is necessary evidence.\n- \
         If blocked or uncertain, say why and name the smallest missing input. Never trade \
         correctness for brevity.\n\nRuntime notes:\n- Bash calls reset cwd; use absolute \
         paths.\n- Relevant file references must be absolute. Avoid emojis and do not use a colon \
         before tool calls.\n\nEnvironment: working directory is {working_dir}, OS is {os}, shell \
         is {shell}.",
        agent_body.trim(),
    )
}
/// 将 Agent 列表格式化为模型可读的文本，供 system prompt 和错误消息使用。
fn format_agents_for_model(agents: &[agent::AgentConfig]) -> String {
    if agents.is_empty() {
        return String::from("No agents configured.");
    }

    let mut lines = Vec::with_capacity(agents.len() + 1);
    lines.push(String::from(
        "Available agents (use the name before the colon as subagentType):",
    ));
    for agent in agents {
        lines.push(format!("- {}: {}", agent.name, agent.description));
    }
    lines.join("\n")
}

// ─── 测试 ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_catalog_and_prompt_metadata_keep_distinct_delegation_responsibilities() {
        let configured = vec![agent::AgentConfig {
            id: "code-reviewer".into(),
            name: "code-reviewer".into(),
            description: "Use for behavior-focused code review".into(),
            body: "Review carefully.".into(),
            tool_selection: None,
        }];
        let rendered = format_agents_for_model(&configured);
        for expected in [
            "Available agents",
            "code-reviewer",
            "Use for behavior-focused code review",
            "subagentType",
        ] {
            assert!(rendered.contains(expected));
        }
        assert_eq!(format_agents_for_model(&[]), "No agents configured.");

        let agents = agent::builtin_agents();
        let by_id = |id: &str| agents.iter().find(|agent| agent.id == id).unwrap();
        assert!(
            by_id("explore")
                .description
                .contains("before the main agent makes a design")
        );
        assert!(
            by_id("execute")
                .description
                .contains("concrete plan defined by the main agent")
        );
        assert!(
            by_id("reviewer")
                .description
                .contains("after implementation")
        );
        assert!(
            by_id("explore")
                .body
                .contains("complete the delegated investigation")
        );
        assert!(
            by_id("explore")
                .body
                .contains("report the concrete blocker")
        );

        let metadata = agent_tool_prompt();
        assert!(
            metadata
                .guide
                .contains("instead of forcing a fixed workflow")
        );
        assert!(metadata.guide.contains("used independently or combined"));
        assert_eq!(metadata.examples.len(), 1);
        assert!(metadata.examples[0].contains("work directly"));

        let enhanced = enhance_agent_prompt("Role guidance.", "/workspace");
        assert!(enhanced.contains("Return a decision packet, not a work diary"));
        assert!(enhanced.contains("within about 600 tokens"));
        assert!(enhanced.contains("Never trade correctness for brevity"));
        assert!(enhanced.contains("working directory is /workspace"));

        let status = agent_status(&[
            LlmMessage {
                role: LlmRole::Assistant,
                content: vec![LlmContent::ToolCall {
                    provider_call_id: None,
                    call_id: "running-agent".into(),
                    name: AGENT_TOOL_NAME.into(),
                    arguments: json!({"description": "inspect compact flow"}),
                    raw_arguments: None,
                }],
                name: None,
                reasoning_content: None,
            },
            LlmMessage::tool(
                AGENT_TOOL_NAME,
                "running-agent",
                "task_id: task-1\nstatus: running",
                false,
            ),
            LlmMessage::tool(AGENT_TOOL_NAME, "unknown-agent", "worker failed", true),
        ])
        .expect("agent results contribute compact status");
        assert!(status.contains("inspect compact flow: running"));
        assert!(status.contains("agent task: failed"));
    }

    #[tokio::test]
    async fn rejects_background_worktree_and_invalid_or_empty_subagent_type() {
        use astrcode_extension_sdk::testing::ToolContextBuilder;

        let handler = AgentToolHandler {
            shared: Arc::new(AgentShared::new()),
        };

        // waitForResult: false + isolation: "worktree" must fail with InvalidInput.
        let bg_wt_ctx = ToolContextBuilder::new("astrcode-agent-tools", AGENT_TOOL_NAME)
            .arguments(json!({
                "description": "background worktree",
                "prompt": "do work",
                "subagentType": "explore",
                "waitForResult": false,
                "isolation": "worktree"
            }))
            .build();
        let err = handler.execute(bg_wt_ctx).await.unwrap_err();
        assert!(
            matches!(err, ExtensionError::InvalidInput { ref message, .. } if message.contains("worktree")),
            "expected InvalidInput for waitForResult=false + worktree, got {err:?}"
        );

        // Empty / whitespace subagentType must fail with InvalidInput instead of picking first
        // agent.
        for bad_args in [
            json!({ "description": "empty type", "prompt": "do work", "subagentType": "" }),
            json!({ "description": "blank type", "prompt": "do work", "subagentType": "   " }),
            json!({ "description": "missing type", "prompt": "do work" }),
            json!({ "description": "unknown type", "prompt": "do work", "subagentType": "no-such-agent" }),
        ] {
            let ctx = ToolContextBuilder::new("astrcode-agent-tools", AGENT_TOOL_NAME)
                .arguments(bad_args)
                .build();
            let err = handler.execute(ctx).await.unwrap_err();
            assert!(
                matches!(err, ExtensionError::InvalidInput { .. }),
                "expected InvalidInput for invalid subagentType, got {err:?}"
            );
        }
    }
}
