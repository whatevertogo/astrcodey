//! LLM tools and lifecycle hooks for Personal & Coding Agent memory.

use std::sync::Arc;

use astrcode_extension_sdk::{
    extension::{
        ExtensionCall, ExtensionError, HookResult, LifecycleContext, LifecycleHandler,
        PostCompactContext, PostCompactHandler, PreCompactContext, PreCompactHandler,
        PreCompactResult, PreparedProviderContribution, PreparedProviderEffect, PromptBuildContext,
        PromptBuildHandler, PromptContributions, ProviderContext, ProviderContributionHandler,
        ProviderContributionId, ProviderSettlementContext, ToolContext, ToolHandler,
        ToolPlanContext,
    },
    llm::{LlmContent, LlmMessage, LlmRole},
    tool::{HostResource, ResourceAccess, ToolDefinition, ToolOrigin, ToolPlan, ToolResult},
};
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::{
    config::MemoryConfig,
    consolidation,
    engine::{MemoryEngine, db_err},
    model::{
        MemoStatus, MemoryDomain, MemoryKind, MemorySource, OWNER_NAMESPACE, RecallMode,
        UpsertMemoryInput, project_namespace,
    },
    prompts,
    tokenizer::is_do_not_remember_intent,
    workers::MemoryWorkers,
};

pub(crate) const MEMORY_SAVE_TOOL: &str = "memory_save";
pub(crate) const MEMORY_DELETE_TOOL: &str = "memory_delete";
pub(crate) const MEMORY_LIST_TOOL: &str = "memory_list";
pub(crate) const MEMORY_SEARCH_TOOL: &str = "memory_search";
pub(crate) const MEMORY_TRACE_RAW_TOOL: &str = "memory_trace_raw";
pub(crate) const MEMORY_SOUL_TOOL: &str = "memory_soul_update";
pub(crate) const MEMORY_MEMO_TOOL: &str = "memory_memo";

pub(crate) const MEMORY_CREATED_EVENT_TYPE: &str = "memory.created";
pub(crate) const MEMORY_DELETED_EVENT_TYPE: &str = "memory.deleted";

const MAX_SEARCH_LIMIT: usize = 32;
const DEFAULT_SEARCH_LIMIT: usize = 16;

// ─── Tool Definitions ───────────────────────────────────────────────────

pub(crate) fn memory_save_definition() -> ToolDefinition {
    ToolDefinition {
        name: MEMORY_SAVE_TOOL.to_owned(),
        description: prompts::SAVE_TOOL_DESC.to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "content": { "type": "string", "description": "Durable fact, preference, experience, or lesson to store" },
                "category": { "type": "string", "enum": ["user_pref", "project_ctx", "decision", "general", "health", "constraint", "identity", "preference", "relationship"], "description": "Domain/category. Default: general" },
                "kind": { "type": "string", "enum": ["semantic", "episodic", "reflective"], "description": "Memory morphology. Default: semantic" },
                "memory_key": { "type": "string", "description": "Optional canonical dot slot (e.g. health.allergy, preference.coffee, coding.test_runner) for conflict-free overwrite" },
                "importance": { "type": "integer", "minimum": 1, "maximum": 10, "description": "Importance 1-10 (default 7)" },
                "entities": { "type": "array", "items": { "type": "string" }, "description": "Optional entity tags for graph linking" },
                "replace_match": { "type": "string", "description": "Substring of existing entry to update in place" }
            },
            "required": ["content"]
        }),
        strict: true,
        origin: ToolOrigin::Bundled,
    }
}

pub(crate) fn memory_delete_definition() -> ToolDefinition {
    ToolDefinition {
        name: MEMORY_DELETE_TOOL.to_owned(),
        description: prompts::DELETE_TOOL_DESC.to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "match": { "type": "string", "description": "Substring to match (case-insensitive)" },
                "id": { "type": "string", "description": "Optional exact memory ID to delete" }
            }
        }),
        strict: true,
        origin: ToolOrigin::Bundled,
    }
}

pub(crate) fn memory_search_definition(name: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.to_owned(),
        description: prompts::SEARCH_TOOL_DESC.to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Search query; omit for recent entries" },
                "limit": { "type": "integer", "description": "Max entries (default 16, max 32)", "minimum": 1, "maximum": 32 },
                "scope": { "type": "string", "description": "Optional namespace filter (e.g. owner, project, all)" }
            }
        }),
        strict: true,
        origin: ToolOrigin::Bundled,
    }
}

pub(crate) fn memory_trace_raw_definition() -> ToolDefinition {
    ToolDefinition {
        name: MEMORY_TRACE_RAW_TOOL.to_owned(),
        description: prompts::TRACE_RAW_TOOL_DESC.to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "memory_id": { "type": "string", "description": "ID of the memory to trace back to original transcript" },
                "context_window": { "type": "integer", "minimum": 0, "maximum": 10, "description": "Extra surrounding turns to include (default 2)" }
            },
            "required": ["memory_id"]
        }),
        strict: true,
        origin: ToolOrigin::Bundled,
    }
}

pub(crate) fn memory_soul_definition() -> ToolDefinition {
    ToolDefinition {
        name: MEMORY_SOUL_TOOL.to_owned(),
        description: prompts::SOUL_TOOL_DESC.to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "content": { "type": "string", "description": "New Soul markdown text; omit to read current Soul" }
            }
        }),
        strict: true,
        origin: ToolOrigin::Bundled,
    }
}

pub(crate) fn memory_memo_definition() -> ToolDefinition {
    ToolDefinition {
        name: MEMORY_MEMO_TOOL.to_owned(),
        description: prompts::MEMO_TOOL_DESC.to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["list", "upsert", "done", "snooze", "archive"], "description": "Operation to perform" },
                "id": { "type": "string", "description": "Memo ID for update/status actions" },
                "title": { "type": "string", "description": "Short memo title (for upsert)" },
                "detail": { "type": "string", "description": "Optional detail notes" },
                "priority": { "type": "integer", "minimum": 1, "maximum": 10 },
                "due_at": { "type": "string", "description": "Optional ISO date e.g. 2026-12-20" }
            },
            "required": ["action"]
        }),
        strict: true,
        origin: ToolOrigin::Bundled,
    }
}

// ─── Save Tool Handler ──────────────────────────────────────────────────

pub(crate) struct MemorySaveHandler {
    pub engine: Arc<MemoryEngine>,
    pub workers: Arc<MemoryWorkers>,
    pub config: Arc<RwLock<MemoryConfig>>,
}

#[derive(Deserialize)]
struct SaveArgs {
    content: String,
    #[serde(default = "default_category")]
    category: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    memory_key: Option<String>,
    #[serde(default)]
    importance: Option<u8>,
    #[serde(default)]
    entities: Vec<String>,
    #[serde(default)]
    replace_match: Option<String>,
}

fn default_category() -> String {
    "general".to_owned()
}

#[async_trait::async_trait]
impl ToolHandler for MemorySaveHandler {
    async fn plan(&self, _ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        Ok(ToolPlan::new([
            ResourceAccess::host(HostResource::Session),
            ResourceAccess::host(HostResource::Event),
            ResourceAccess::host(HostResource::Model),
        ]))
    }

    async fn execute(
        &self,
        ctx: ToolContext,
    ) -> Result<astrcode_extension_sdk::tool::ToolExecutionResult, ExtensionError> {
        let args: SaveArgs = ctx.arguments()?;
        let working_dir = ctx.working_dir().to_string_lossy().into_owned();
        let session_id = ctx.session_id().to_string();
        let domain = MemoryDomain::parse_or_legacy(&args.category);
        let kind = args
            .kind
            .as_deref()
            .and_then(MemoryKind::parse)
            .unwrap_or(MemoryKind::Semantic);

        let (primary_ns, overlays, binding) = self
            .engine
            .resolve_session_scopes(Some(&session_id), Some(&working_dir))?;
        let target_ns = if primary_ns == OWNER_NAMESPACE
            && matches!(domain, MemoryDomain::ProjectCtx | MemoryDomain::Decision)
        {
            overlays
                .into_iter()
                .find(|ns| ns.starts_with("project:"))
                .unwrap_or_else(|| project_namespace(&working_dir))
        } else {
            primary_ns
        };
        let subject_id = binding
            .map(|b| b.primary_subject)
            .unwrap_or_else(|| OWNER_NAMESPACE.to_owned());

        let has_slot_or_replace = args
            .memory_key
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || args
                .replace_match
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());

        let eng = Arc::clone(&self.engine);
        let content_for_emit = args.content.clone();
        let category_for_emit = args.category.clone();
        let target_ns_c = target_ns.clone();

        let (similar, outcome) = tokio::task::spawn_blocking(move || {
            let db = eng.db()?;
            if !has_slot_or_replace {
                let similar = db
                    .find_similar_contents(&target_ns_c, &args.content)
                    .map_err(db_err)?;
                if !similar.is_empty() {
                    return Ok((Some(similar), None));
                }
            }
            let res = eng.upsert_memory(UpsertMemoryInput {
                namespace: target_ns_c,
                kind,
                domain,
                subject_id,
                actor_id: None,
                memory_key: args.memory_key,
                content: args.content,
                importance: args.importance.unwrap_or(7),
                confidence: 1.0,
                source: MemorySource::Manual,
                soft_inferred: false,
                occurred_at: None,
                raw_ref: None,
                replaces: args.replace_match,
                entities: args.entities,
                triples: Vec::new(),
            })?;
            Ok::<_, ExtensionError>((None, Some(res)))
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;

        if let Some(similar) = similar {
            return Ok(ToolResult::success(format!(
                "Similar memories already exist in `{target_ns}`:\n{}\n\nRetry with \
                 `replace_match` or `memory_key` to update in place.",
                similar
                    .iter()
                    .map(|s| format!("- {s}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ))
            .into());
        }

        if let Some(outcome) = outcome {
            self.workers.request_vector_backfill();
            let payload = json!({
                "id": outcome.id,
                "namespace": target_ns,
                "category": category_for_emit,
                "action": outcome.action,
                "content": content_for_emit,
            });
            if let Err(error) = ctx.events().emit(MEMORY_CREATED_EVENT_TYPE, &payload).await {
                tracing::warn!(%error, "memory creation event was not published");
            }
            if self.config.read().auto_extract_after_save {
                self.workers
                    .request_session_consolidation(session_id, working_dir, None);
            }
            return Ok(ToolResult::success(format!(
                "Memory {} (id: {}, namespace: {}).",
                outcome.action, outcome.id, target_ns
            ))
            .into());
        }

        Ok(ToolResult::success("Memory unchanged.".to_owned()).into())
    }
}

// ─── Delete Tool Handler ────────────────────────────────────────────────

pub(crate) struct MemoryDeleteHandler {
    pub engine: Arc<MemoryEngine>,
}

#[derive(Deserialize)]
struct DeleteArgs {
    #[serde(rename = "match", default)]
    match_pattern: Option<String>,
    #[serde(default)]
    id: Option<String>,
}

#[async_trait::async_trait]
impl ToolHandler for MemoryDeleteHandler {
    async fn plan(&self, _ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        Ok(ToolPlan::new([
            ResourceAccess::host(HostResource::Session),
            ResourceAccess::host(HostResource::Event),
        ]))
    }

    async fn execute(
        &self,
        ctx: ToolContext,
    ) -> Result<astrcode_extension_sdk::tool::ToolExecutionResult, ExtensionError> {
        let args: DeleteArgs = ctx.arguments()?;
        let working_dir = ctx.working_dir().to_string_lossy().into_owned();
        let session_id = ctx.session_id().to_string();
        let (primary_ns, overlays, _) = self
            .engine
            .resolve_session_scopes(Some(&session_id), Some(&working_dir))?;

        let mut scopes = vec![primary_ns];
        for o in overlays {
            if !scopes.contains(&o) {
                scopes.push(o);
            }
        }

        let eng = Arc::clone(&self.engine);
        let id_opt = args.id.filter(|s| !s.trim().is_empty());
        let pat_opt = args.match_pattern.filter(|s| !s.trim().is_empty());
        if id_opt.is_none() && pat_opt.is_none() {
            return Ok(
                ToolResult::success("Provide `id` or `match`. Nothing deleted.".to_owned()).into(),
            );
        }

        let pat_for_emit = pat_opt
            .clone()
            .or_else(|| id_opt.clone())
            .unwrap_or_default();
        let (batches, removed_lines) = tokio::task::spawn_blocking(move || {
            let db = eng.db()?;
            let mut batches = Vec::new();
            let mut lines = Vec::new();
            for ns in &scopes {
                let id_slice = id_opt.as_ref().map(|id| vec![id.clone()]);
                let (batch, deleted) = db
                    .soft_delete_memories(ns, id_slice.as_deref(), pat_opt.as_deref(), false)
                    .map_err(db_err)?;
                if let Some(b) = batch {
                    batches.push(format!("{ns}:{b}"));
                }
                if !deleted.is_empty() {
                    eng.index_cache().invalidate(ns);
                    for r in deleted {
                        lines.push(format!(
                            "[{}|{}] {} (id:{})",
                            r.namespace,
                            r.domain.as_str(),
                            r.content,
                            r.id
                        ));
                    }
                }
            }
            Ok::<_, ExtensionError>((batches, lines))
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;

        if !removed_lines.is_empty() {
            let payload = json!({
                "match": pat_for_emit,
                "deletedCount": removed_lines.len(),
                "batches": batches,
            });
            if let Err(error) = ctx.events().emit(MEMORY_DELETED_EVENT_TYPE, &payload).await {
                tracing::warn!(%error, "memory deletion event was not published");
            }
            Ok(ToolResult::success(format!(
                "Soft-deleted {} entries (undo batches: {}):\n{}",
                removed_lines.len(),
                batches.join(", "),
                removed_lines.join("\n")
            ))
            .into())
        } else {
            Ok(ToolResult::success("No matching memories found to delete.".to_owned()).into())
        }
    }
}

// ─── Search / List Tool Handler ─────────────────────────────────────────

pub(crate) struct MemorySearchHandler {
    pub engine: Arc<MemoryEngine>,
}

#[derive(Deserialize)]
pub(crate) struct SearchArgs {
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default = "default_search_limit")]
    pub limit: usize,
    #[serde(default)]
    pub scope: Option<String>,
}

const fn default_search_limit() -> usize {
    DEFAULT_SEARCH_LIMIT
}

#[async_trait::async_trait]
impl ToolHandler for MemorySearchHandler {
    async fn plan(&self, _ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        Ok(ToolPlan::host(HostResource::Session))
    }

    async fn execute(
        &self,
        ctx: ToolContext,
    ) -> Result<astrcode_extension_sdk::tool::ToolExecutionResult, ExtensionError> {
        let args: SearchArgs = ctx.arguments()?;
        let working_dir = ctx.working_dir().to_string_lossy().into_owned();
        let session_id = ctx.session_id().to_string();
        let limit = args.limit.clamp(1, MAX_SEARCH_LIMIT);

        let (primary_ns, overlays, _) = self
            .engine
            .resolve_session_scopes(Some(&session_id), Some(&working_dir))?;
        let scopes = match args.scope.as_deref().map(str::trim) {
            Some("owner") => vec![OWNER_NAMESPACE.to_owned()],
            Some("project") => vec![project_namespace(&working_dir)],
            Some(custom) if !custom.is_empty() && custom != "all" => vec![custom.to_owned()],
            _ => {
                let mut all = vec![primary_ns];
                for o in overlays {
                    if !all.contains(&o) {
                        all.push(o);
                    }
                }
                all
            },
        };

        if let Some(q) = args.query.filter(|s| !s.trim().is_empty()) {
            let output = self
                .engine
                .recall_async(
                    scopes,
                    q,
                    RecallMode::Explicit,
                    Some(session_id),
                    limit,
                    usize::MAX,
                    0.0,
                    false,
                )
                .await?;
            if output.items.is_empty() {
                return Ok(ToolResult::success("No matching memories found.".to_owned()).into());
            }
            let lines: Vec<String> = output
                .items
                .iter()
                .map(|i| {
                    let raw_tag = i.raw_ref.as_ref().map(|_| " [traceable]").unwrap_or("");
                    format!(
                        "- [{}|{}|{}] {} (score:{:.2}, id:{}){}",
                        i.namespace,
                        i.kind.as_str(),
                        i.domain.as_str(),
                        i.content,
                        i.score,
                        i.id,
                        raw_tag
                    )
                })
                .collect();
            return Ok(ToolResult::success(format!(
                "{} matching memories:\n{}",
                lines.len(),
                lines.join("\n")
            ))
            .into());
        }

        let eng = Arc::clone(&self.engine);
        let lines = tokio::task::spawn_blocking(move || {
            let db = eng.db()?;
            let mut out = Vec::new();
            for ns in scopes {
                let recs = db.load_recallable_memories(&ns).map_err(db_err)?;
                for r in recs {
                    out.push(format!(
                        "- [{}|{}|{}] {} (id:{})",
                        r.namespace,
                        r.kind.as_str(),
                        r.domain.as_str(),
                        r.content,
                        r.id
                    ));
                    if out.len() >= limit {
                        return Ok::<_, ExtensionError>(out);
                    }
                }
            }
            Ok(out)
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;

        if lines.is_empty() {
            Ok(ToolResult::success("No memories found.".to_owned()).into())
        } else {
            Ok(
                ToolResult::success(format!("{} entries:\n{}", lines.len(), lines.join("\n")))
                    .into(),
            )
        }
    }
}

// ─── Trace Raw Tool Handler (Index-to-Raw) ──────────────────────────────

pub(crate) struct MemoryTraceRawHandler {
    pub engine: Arc<MemoryEngine>,
}

#[derive(Deserialize)]
struct TraceRawArgs {
    memory_id: String,
    #[serde(default = "default_context_window")]
    context_window: usize,
}

const fn default_context_window() -> usize {
    2
}

#[async_trait::async_trait]
impl ToolHandler for MemoryTraceRawHandler {
    async fn plan(&self, _ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        Ok(ToolPlan::host(HostResource::Session))
    }

    async fn execute(
        &self,
        ctx: ToolContext,
    ) -> Result<astrcode_extension_sdk::tool::ToolExecutionResult, ExtensionError> {
        let args: TraceRawArgs = ctx.arguments()?;
        let db = self.engine.db()?;
        let rec = db
            .get_memory(&args.memory_id)
            .map_err(db_err)?
            .ok_or_else(|| {
                ExtensionError::invalid_input(
                    format!("memory '{}' not found", args.memory_id),
                    None,
                )
            })?;
        let Some(raw_ref) = rec.raw_ref else {
            return Ok(ToolResult::success(format!(
                "Memory `{}` has no original transcript pointer (manually entered): {}",
                rec.id, rec.content
            ))
            .into());
        };
        let inspect = ctx
            .host()
            .session_inspect()
            .map_err(|e| ExtensionError::Internal(e.to_string()))?;
        let turns =
            consolidation::trace_raw_messages(&inspect, &raw_ref, args.context_window.min(10))
                .await?;
        Ok(ToolResult::success(
            serde_json::to_string_pretty(&json!({
                "memoryId": rec.id,
                "summary": rec.content,
                "sourceSessionId": raw_ref.session_id,
                "seqFrom": raw_ref.seq_from,
                "seqTo": raw_ref.seq_to,
                "originalMessages": turns
            }))
            .unwrap_or_default(),
        )
        .into())
    }
}

// ─── Soul & Memo Tool Handlers ──────────────────────────────────────────

pub(crate) struct MemorySoulHandler {
    pub engine: Arc<MemoryEngine>,
}

#[derive(Deserialize)]
struct SoulArgs {
    #[serde(default)]
    content: Option<String>,
}

#[async_trait::async_trait]
impl ToolHandler for MemorySoulHandler {
    async fn plan(&self, _ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        Ok(ToolPlan::host(HostResource::Session))
    }

    async fn execute(
        &self,
        ctx: ToolContext,
    ) -> Result<astrcode_extension_sdk::tool::ToolExecutionResult, ExtensionError> {
        let args: SoulArgs = ctx.arguments()?;
        let working_dir = ctx.working_dir().to_string_lossy().into_owned();
        let (primary_ns, _, _) = self
            .engine
            .resolve_session_scopes(Some(ctx.session_id().as_str()), Some(&working_dir))?;
        let db = self.engine.db()?;
        if let Some(content) = args.content {
            let doc = db
                .update_soul(&primary_ns, &content, "tool", None)
                .map_err(db_err)?;
            return Ok(ToolResult::success(format!(
                "Soul updated for `{}` (rev {}). Changes apply to next session or after compact.",
                doc.namespace, doc.revision
            ))
            .into());
        }
        match db.get_soul(&primary_ns).map_err(db_err)? {
            Some(doc) => Ok(ToolResult::success(format!(
                "Soul for `{}` (rev {}):\n{}",
                doc.namespace, doc.revision, doc.content
            ))
            .into()),
            None => {
                Ok(ToolResult::success(format!("No Soul configured for `{primary_ns}`.")).into())
            },
        }
    }
}

pub(crate) struct MemoryMemoHandler {
    pub engine: Arc<MemoryEngine>,
}

#[derive(Deserialize)]
struct MemoArgs {
    action: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    priority: Option<u8>,
    #[serde(default)]
    due_at: Option<String>,
}

#[async_trait::async_trait]
impl ToolHandler for MemoryMemoHandler {
    async fn plan(&self, _ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        Ok(ToolPlan::host(HostResource::Session))
    }

    async fn execute(
        &self,
        ctx: ToolContext,
    ) -> Result<astrcode_extension_sdk::tool::ToolExecutionResult, ExtensionError> {
        let args: MemoArgs = ctx.arguments()?;
        let working_dir = ctx.working_dir().to_string_lossy().into_owned();
        let (primary_ns, _, _) = self
            .engine
            .resolve_session_scopes(Some(ctx.session_id().as_str()), Some(&working_dir))?;
        let db = self.engine.db()?;

        match args.action.as_str() {
            "list" => {
                let memos = db.list_memos(&primary_ns, None, 30).map_err(db_err)?;
                if memos.is_empty() {
                    return Ok(ToolResult::success("No memos found.".to_owned()).into());
                }
                let lines: Vec<String> = memos
                    .iter()
                    .map(|m| {
                        let due = m
                            .due_at
                            .as_deref()
                            .map(|d| format!(" due:{d}"))
                            .unwrap_or_default();
                        format!(
                            "- [{}|p{}{}] {} (id:{})",
                            m.status.as_str(),
                            m.priority,
                            due,
                            m.title,
                            m.id
                        )
                    })
                    .collect();
                Ok(ToolResult::success(lines.join("\n")).into())
            },
            "upsert" => {
                let title = args.title.ok_or_else(|| {
                    ExtensionError::invalid_input("memo upsert requires `title`", None)
                })?;
                let memo = db
                    .upsert_memo(
                        &primary_ns,
                        args.id.as_deref(),
                        &title,
                        args.detail.as_deref().unwrap_or(""),
                        args.priority.unwrap_or(5),
                        args.due_at.as_deref(),
                        None,
                    )
                    .map_err(db_err)?;
                Ok(
                    ToolResult::success(format!("Saved memo `{}` (id: {}).", memo.title, memo.id))
                        .into(),
                )
            },
            "done" | "snooze" | "archive" => {
                let id = args.id.ok_or_else(|| {
                    ExtensionError::invalid_input("memo status change requires `id`", None)
                })?;
                let status = match args.action.as_str() {
                    "done" => MemoStatus::Done,
                    "snooze" => MemoStatus::Snoozed,
                    _ => MemoStatus::Archived,
                };
                let memo = db
                    .set_memo_status(&primary_ns, &id, status)
                    .map_err(db_err)?;
                Ok(ToolResult::success(format!(
                    "Memo `{}` marked {}.",
                    memo.title,
                    memo.status.as_str()
                ))
                .into())
            },
            other => Err(ExtensionError::invalid_input(
                format!("unknown memo action '{other}'"),
                None,
            )),
        }
    }
}

// ─── PromptBuild Hook (Frozen Soul + Safety + Profile + Memo + Catalog) ─

pub(crate) struct MemoryPromptBuildHandler {
    pub engine: Arc<MemoryEngine>,
}

#[async_trait::async_trait]
impl PromptBuildHandler for MemoryPromptBuildHandler {
    async fn handle(&self, ctx: PromptBuildContext) -> Result<PromptContributions, ExtensionError> {
        let engine = Arc::clone(&self.engine);
        let session_id = ctx.session_id().to_string();
        let working_dir = ctx.working_dir().to_string_lossy().into_owned();

        let compiled = tokio::task::spawn_blocking(move || {
            engine.compile_frozen_session_profile(&session_id, Some(&working_dir))
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))??;

        let body = prompts::resident_memory_prompt(&compiled.prompt_text);
        Ok(PromptContributions {
            additional_instructions: vec![body],
            ..Default::default()
        })
    }
}

// ─── Real-Time Per-Turn Recall Provider (ProviderContribution) ──────────

pub(crate) struct MemoryRealtimeRecallProvider {
    pub engine: Arc<MemoryEngine>,
    pub config: Arc<RwLock<MemoryConfig>>,
}

#[async_trait::async_trait]
impl ProviderContributionHandler for MemoryRealtimeRecallProvider {
    async fn prepare(
        &self,
        ctx: ProviderContext,
    ) -> Result<Option<PreparedProviderContribution>, ExtensionError> {
        let cfg = self.config.read().clone();
        if !cfg.inject_project_memories_per_turn {
            return Ok(None);
        }

        // Only run auto-recall when the latest message is a fresh user turn (skip mid-turn tool
        // loops).
        let Some(latest_user_text) = latest_fresh_user_message(ctx.shared_messages()) else {
            return Ok(None);
        };

        let session_id = ctx.session_id().to_string();
        let working_dir = ctx.working_dir().to_string_lossy().into_owned();
        let (primary_ns, overlays, _) = self
            .engine
            .resolve_session_scopes(Some(&session_id), Some(&working_dir))?;
        let mut scopes = vec![primary_ns];
        for o in overlays {
            if !scopes.contains(&o) {
                scopes.push(o);
            }
        }

        let max_items = cfg
            .auto_recall_max_items
            .min(cfg.max_injected_project_memories)
            .max(1);
        let max_chars = cfg
            .auto_recall_max_chars
            .min(cfg.max_injected_memory_chars)
            .max(80);

        let output = self
            .engine
            .recall_async(
                scopes,
                latest_user_text,
                RecallMode::Auto,
                Some(session_id.clone()),
                max_items,
                max_chars,
                cfg.min_project_memory_score as f32,
                false,
            )
            .await?;

        if output.items.is_empty() {
            return Ok(None);
        }

        let contribution_id = format!("mem_rec_{}", Uuid::new_v4());
        self.engine
            .stage_pending_delivery(contribution_id.clone(), session_id, &output.items);

        let formatted = prompts::auto_recall_injection(&output.items);
        Ok(Some(PreparedProviderContribution::new(
            ProviderContributionId::new(contribution_id),
            PreparedProviderEffect::AppendMessages(vec![LlmMessage::user(formatted)]),
        )))
    }

    async fn acknowledge(&self, ctx: ProviderSettlementContext) -> Result<(), ExtensionError> {
        let acked = self
            .engine
            .acknowledge_delivery(ctx.contribution_id().as_str());
        if !acked.is_empty()
            && let Ok(db) = self.engine.db()
        {
            let _ =
                tokio::task::spawn_blocking(move || db.record_access_reinforcement(&acked, false))
                    .await;
        }
        Ok(())
    }
}

fn latest_fresh_user_message(messages: &[Arc<LlmMessage>]) -> Option<String> {
    let last = messages.last()?;
    if last.role != LlmRole::User {
        return None;
    }
    let text = last
        .content
        .iter()
        .filter_map(|c| match c {
            LlmContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with("<recalled-memory>") {
        return None;
    }
    Some(trimmed.to_owned())
}

// ─── TurnEnd Hook (Same-Turn Suppression + Incremental Threshold Trigger) ─

pub(crate) struct MemoryTurnEndHandler {
    pub engine: Arc<MemoryEngine>,
    pub workers: Arc<MemoryWorkers>,
    pub config: Arc<RwLock<MemoryConfig>>,
}

#[async_trait::async_trait]
impl LifecycleHandler for MemoryTurnEndHandler {
    async fn handle(&self, ctx: LifecycleContext) -> Result<HookResult, ExtensionError> {
        let cfg = self.config.read().clone();
        let session_id = ctx.session_id().to_string();
        let working_dir = ctx.working_dir().to_string_lossy().into_owned();

        // Same-turn do-not-remember propagation: suppress both user prompt and assistant echo.
        if let Some(exchange) = ctx.last_exchange()
            && is_do_not_remember_intent(&exchange.user_message)
            && let Ok(inspect) = ctx.host().session_inspect()
            && let Ok(snap) = inspect.snapshot(&session_id).await
            && let Ok(latest_seq) = snap.snapshot.cursor.parse::<u64>()
        {
            let from_seq = latest_seq.saturating_sub(1);
            if let Ok(db) = self.engine.db() {
                let _ = db.record_suppressed_turn(
                    &session_id,
                    from_seq,
                    latest_seq,
                    "user_do_not_remember",
                );
            }
            return Ok(HookResult::Allow);
        }

        if cfg.auto_extract
            && self
                .engine
                .record_turn_and_check_threshold(&session_id, cfg.consolidation_turn_threshold)
        {
            self.workers
                .request_session_consolidation(session_id, working_dir, None);
        }
        Ok(HookResult::Allow)
    }
}

// ─── SessionStart / PreCompact / PostCompact Hooks ──────────────────────

pub(crate) struct MemorySessionStartHandler {
    pub engine: Arc<MemoryEngine>,
    pub workers: Arc<MemoryWorkers>,
    pub config: Arc<RwLock<MemoryConfig>>,
}

#[async_trait::async_trait]
impl LifecycleHandler for MemorySessionStartHandler {
    async fn handle(&self, ctx: LifecycleContext) -> Result<HookResult, ExtensionError> {
        let session_id = ctx.session_id().to_string();
        let working_dir = ctx.working_dir().to_string_lossy().into_owned();
        let engine = Arc::clone(&self.engine);
        let wd = working_dir.clone();
        let sid = session_id.clone();
        let _ =
            tokio::task::spawn_blocking(move || engine.preload_session_profile(&sid, Some(&wd)))
                .await;

        if self.config.read().auto_extract {
            self.workers.request_workspace_sweep(working_dir);
        }
        Ok(HookResult::Allow)
    }
}

pub(crate) struct MemoryPreCompactHandler {
    pub workers: Arc<MemoryWorkers>,
    pub config: Arc<RwLock<MemoryConfig>>,
}

#[async_trait::async_trait]
impl PreCompactHandler for MemoryPreCompactHandler {
    async fn handle(&self, ctx: PreCompactContext) -> Result<PreCompactResult, ExtensionError> {
        if self.config.read().auto_extract {
            self.workers.request_session_consolidation(
                ctx.session_id().to_string(),
                ctx.working_dir().to_string_lossy().into_owned(),
                None,
            );
        }
        Ok(PreCompactResult::Allow)
    }
}

pub(crate) struct MemoryPostCompactHandler {
    pub engine: Arc<MemoryEngine>,
}

#[async_trait::async_trait]
impl PostCompactHandler for MemoryPostCompactHandler {
    async fn handle(&self, ctx: PostCompactContext) -> Result<(), ExtensionError> {
        self.engine.on_session_compacted(ctx.session_id().as_str());
        Ok(())
    }
}
