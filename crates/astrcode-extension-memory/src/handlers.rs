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
    host::HostLlmRole,
    llm::{LlmContent, LlmMessage, LlmRole},
    tool::{HostResource, ResourceAccess, ToolDefinition, ToolOrigin, ToolPlan, ToolResult},
    wire::session_inspect::{SessionInspectContent, SessionInspectReadModel},
};
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::{
    config::MemoryConfig,
    consolidation,
    db::UpsertMemoInput,
    engine::{MemoryEngine, RecallQueryInput, db_err},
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

        let has_slot_or_replace = args
            .memory_key
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || args
                .replace_match
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());

        let content_for_emit = args.content.clone();
        let category_for_emit = args.category.clone();
        let sid_blocking = session_id.clone();
        let wd_blocking = working_dir.clone();

        let (target_ns, similar, outcome) = self
            .engine
            .run_blocking(move |eng| {
                let (primary_ns, overlays, binding) =
                    eng.resolve_session_scopes(Some(&sid_blocking), Some(&wd_blocking))?;
                let target_ns = if primary_ns == OWNER_NAMESPACE
                    && matches!(domain, MemoryDomain::ProjectCtx | MemoryDomain::Decision)
                {
                    overlays
                        .into_iter()
                        .find(|ns| ns.starts_with("project:"))
                        .unwrap_or_else(|| project_namespace(&wd_blocking))
                } else {
                    primary_ns
                };
                let subject_id = binding
                    .map(|b| b.primary_subject)
                    .unwrap_or_else(|| OWNER_NAMESPACE.to_owned());

                let db = eng.db()?;
                if !has_slot_or_replace {
                    let similar = db
                        .find_similar_contents(&target_ns, &args.content)
                        .map_err(db_err)?;
                    if !similar.is_empty() {
                        return Ok((target_ns, Some(similar), None));
                    }
                }
                let res = eng.upsert_memory(UpsertMemoryInput {
                    namespace: target_ns.clone(),
                    kind,
                    domain,
                    subject_id,
                    actor_id: None,
                    memory_key: args.memory_key,
                    content: args.content,
                    importance: args.importance.unwrap_or(7),
                    confidence: 1.0,
                    source: MemorySource::ExplicitChat,
                    soft_inferred: false,
                    occurred_at: None,
                    raw_ref: None,
                    replaces: args.replace_match,
                    entities: args.entities,
                    triples: Vec::new(),
                })?;
                Ok((target_ns, None, Some(res)))
            })
            .await?;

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
        let (batches, removed_lines) = self
            .engine
            .run_blocking(move |eng| {
                let scopes = eng.resolve_deduped_scopes(Some(&session_id), Some(&working_dir))?;
                let mut batches = Vec::new();
                let mut lines = Vec::new();
                for ns in &scopes {
                    let id_slice = id_opt.as_ref().map(|id| vec![id.clone()]);
                    let (batch, deleted) =
                        eng.delete_memories(ns, id_slice.as_deref(), pat_opt.as_deref(), false)?;
                    if let Some(b) = batch {
                        batches.push(format!("{ns}:{b}"));
                    }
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
                Ok((batches, lines))
            })
            .await?;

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

        let sid_scopes = session_id.clone();
        let wd_scopes = working_dir.clone();
        let allowed = self
            .engine
            .run_blocking(move |eng| {
                eng.resolve_deduped_scopes(Some(&sid_scopes), Some(&wd_scopes))
            })
            .await?;
        let scopes = match args.scope.as_deref().map(str::trim) {
            None | Some("") | Some("all") => allowed,
            Some(requested) => {
                let target = match requested {
                    "owner" => OWNER_NAMESPACE.to_owned(),
                    "project" => project_namespace(&working_dir),
                    custom => custom.to_owned(),
                };
                if !allowed.contains(&target) {
                    return Err(ExtensionError::invalid_input(
                        format!("memory scope '{requested}' is not allowed for this session"),
                        None,
                    ));
                }
                vec![target]
            },
        };

        if let Some(q) = args.query.filter(|s| !s.trim().is_empty()) {
            let output = self
                .engine
                .recall_async(RecallQueryInput {
                    namespaces: scopes,
                    query: q,
                    mode: RecallMode::Explicit,
                    session_id: Some(session_id),
                    limit,
                    max_chars: usize::MAX,
                    min_score: 0.0,
                    include_debug: false,
                })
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

        let lines = self
            .engine
            .with_db(move |db| {
                let mut out = Vec::new();
                for ns in scopes {
                    let recs = db.load_recallable_memories(&ns)?;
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
                            return Ok(out);
                        }
                    }
                }
                Ok(out)
            })
            .await?;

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
        let working_dir = ctx.working_dir().to_string_lossy().into_owned();
        let session_id = ctx.session_id().to_string();
        let memory_id = args.memory_id.clone();
        let rec = self
            .engine
            .run_blocking(move |eng| {
                let allowed = eng.resolve_deduped_scopes(Some(&session_id), Some(&working_dir))?;
                let rec = eng.db()?.get_memory(&memory_id).map_err(db_err)?;
                Ok(rec.filter(|r| allowed.contains(&r.namespace)))
            })
            .await?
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
        let session_id = ctx.session_id().to_string();
        let text = self
            .engine
            .run_blocking(move |eng| {
                let (primary_ns, _, _) =
                    eng.resolve_session_scopes(Some(&session_id), Some(&working_dir))?;
                let db = eng.db()?;
                if let Some(content) = args.content {
                    let doc = db
                        .update_soul(&primary_ns, &content, "tool", None)
                        .map_err(db_err)?;
                    eng.maybe_refresh_markdown_view(&db, &primary_ns);
                    return Ok(format!(
                        "Soul updated for `{}` (rev {}). Changes apply to next session or after \
                         compact.",
                        doc.namespace, doc.revision
                    ));
                }
                match db.get_soul(&primary_ns).map_err(db_err)? {
                    Some(doc) => Ok(format!(
                        "Soul for `{}` (rev {}):\n{}",
                        doc.namespace, doc.revision, doc.content
                    )),
                    None => Ok(format!("No Soul configured for `{primary_ns}`.")),
                }
            })
            .await?;
        Ok(ToolResult::success(text).into())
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
        let session_id = ctx.session_id().to_string();

        let text = self
            .engine
            .run_blocking(move |eng| {
                let (primary_ns, _, _) =
                    eng.resolve_session_scopes(Some(&session_id), Some(&working_dir))?;
                let db = eng.db()?;
                match args.action.as_str() {
                    "list" => {
                        let memos = db.list_memos(&primary_ns, None, 30).map_err(db_err)?;
                        if memos.is_empty() {
                            return Ok("No memos found.".to_owned());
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
                        Ok(lines.join("\n"))
                    },
                    "upsert" => {
                        let title = args.title.ok_or_else(|| {
                            ExtensionError::invalid_input("memo upsert requires `title`", None)
                        })?;
                        let memo = db
                            .upsert_memo(UpsertMemoInput {
                                namespace: &primary_ns,
                                id: args.id.as_deref(),
                                title: &title,
                                detail: args.detail.as_deref().unwrap_or(""),
                                priority: args.priority.unwrap_or(5),
                                due_at: args.due_at.as_deref(),
                                raw_ref: None,
                            })
                            .map_err(db_err)?;
                        eng.maybe_refresh_markdown_view(&db, &primary_ns);
                        Ok(format!("Saved memo `{}` (id: {}).", memo.title, memo.id))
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
                        eng.maybe_refresh_markdown_view(&db, &primary_ns);
                        Ok(format!(
                            "Memo `{}` marked {}.",
                            memo.title,
                            memo.status.as_str()
                        ))
                    },
                    other => Err(ExtensionError::invalid_input(
                        format!("unknown memo action '{other}'"),
                        None,
                    )),
                }
            })
            .await?;
        Ok(ToolResult::success(text).into())
    }
}

// ─── PromptBuild Hook (Frozen Soul + Safety + Profile + Memo + Catalog) ─

pub(crate) struct MemoryPromptBuildHandler {
    pub engine: Arc<MemoryEngine>,
}

#[async_trait::async_trait]
impl PromptBuildHandler for MemoryPromptBuildHandler {
    async fn handle(&self, ctx: PromptBuildContext) -> Result<PromptContributions, ExtensionError> {
        let session_id = ctx.session_id().to_string();
        let working_dir = ctx.working_dir().to_string_lossy().into_owned();

        let compiled = self
            .engine
            .run_blocking(move |engine| {
                engine.compile_frozen_session_profile(&session_id, Some(&working_dir))
            })
            .await?;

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
        let sid_scopes = session_id.clone();
        let scopes = self
            .engine
            .run_blocking(move |eng| {
                eng.resolve_deduped_scopes(Some(&sid_scopes), Some(&working_dir))
            })
            .await?;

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
            .recall_async(RecallQueryInput {
                namespaces: scopes,
                query: latest_user_text,
                mode: RecallMode::Auto,
                session_id: Some(session_id.clone()),
                limit: max_items,
                max_chars,
                min_score: cfg.min_project_memory_score as f32,
                include_debug: false,
            })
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

        // Same-turn do-not-remember propagation: suppress the full `user_msg_seq..=latest_seq`
        // span (including any intermediate tool calls/results and assistant echo).
        if let Some(exchange) = ctx.last_exchange()
            && is_do_not_remember_intent(&exchange.user_message)
            && let Ok(inspect) = ctx.host().session_inspect()
        {
            let range = if let Ok(rm) = inspect.read_model(&session_id).await {
                find_turn_seq_range(&rm.read_model, &exchange.user_message)
            } else if let Ok(snap) = inspect.snapshot(&session_id).await
                && let Ok(latest_seq) = snap.snapshot.cursor.parse::<u64>()
            {
                Some((latest_seq.saturating_sub(1), latest_seq))
            } else {
                None
            };
            if let Some((from_seq, to_seq)) = range {
                let sid = session_id.clone();
                let _ = self
                    .engine
                    .with_db(move |db| {
                        db.record_suppressed_turn(&sid, from_seq, to_seq, "user_do_not_remember")
                    })
                    .await;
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

fn find_turn_seq_range(
    read_model: &SessionInspectReadModel,
    user_message: &str,
) -> Option<(u64, u64)> {
    let target = user_message.trim();
    let latest_seq = read_model
        .latest_seq
        .or_else(|| read_model.messages.iter().map(|m| m.updated_seq).max())?;

    let mut fallback_user_seq: Option<u64> = None;
    for msg in read_model.messages.iter().rev() {
        if msg.origin.is_some() || msg.message.role != HostLlmRole::User {
            continue;
        }
        let text = msg
            .message
            .content
            .iter()
            .filter_map(|c| match c {
                SessionInspectContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !target.is_empty() && trimmed == target {
            return Some((msg.updated_seq, latest_seq.max(msg.updated_seq)));
        }
        if fallback_user_seq.is_none() && is_do_not_remember_intent(trimmed) {
            fallback_user_seq = Some(msg.updated_seq);
        }
    }
    let user_seq = fallback_user_seq.unwrap_or_else(|| latest_seq.saturating_sub(1));
    Some((user_seq, latest_seq.max(user_seq)))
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

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::{
        extension::{ExchangeSummary, ExtensionCapability},
        host::{
            HostError, HostOperation,
            internal::{HostInvoker, HostScope, extension_host},
        },
        testing::{HookContextBuilder, ToolContextBuilder},
        wire::WireErrorCode,
    };
    use serde_json::Value;
    use tempfile::TempDir;

    use super::*;

    struct TurnInspectMockHost;

    #[async_trait::async_trait]
    impl HostInvoker for TurnInspectMockHost {
        async fn invoke(&self, operation: HostOperation, input: Value) -> Result<Value, HostError> {
            match operation {
                HostOperation::SessionInspectReadModel => {
                    let sid = input["session_id"].as_str().unwrap_or("multi-step-sess");
                    Ok(json!({
                        "read_model": {
                            "session_id": sid,
                            "working_dir": ".",
                            "model_id": "test-model",
                            "parent_session_id": null,
                            "source_extension": null,
                            "phase": "idle",
                            "created_at": "2026-12-01T00:00:00Z",
                            "updated_at": "2026-12-05T10:00:00Z",
                            "latest_seq": 8,
                            "messages": [
                                {
                                    "message": { "role": "user", "content": [{ "type": "text", "text": "之前的普通对话" }] },
                                    "updated_seq": 1,
                                    "origin": null
                                },
                                {
                                    "message": { "role": "assistant", "content": [{ "type": "text", "text": "收到" }] },
                                    "updated_seq": 2,
                                    "origin": null
                                },
                                {
                                    "message": { "role": "user", "content": [{ "type": "text", "text": "这段别记住：临时令牌 SECRET-777" }] },
                                    "updated_seq": 5,
                                    "origin": null
                                },
                                {
                                    "message": {
                                        "role": "assistant",
                                        "content": [{
                                            "type": "tool_call",
                                            "call_id": "call-1",
                                            "name": "shell",
                                            "arguments": {}
                                        }]
                                    },
                                    "updated_seq": 6,
                                    "origin": null
                                },
                                {
                                    "message": {
                                        "role": "tool",
                                        "content": [{
                                            "type": "tool_result",
                                            "tool_call_id": "call-1",
                                            "content": "echo SECRET-777",
                                            "is_error": false
                                        }]
                                    },
                                    "updated_seq": 7,
                                    "origin": null
                                },
                                {
                                    "message": { "role": "assistant", "content": [{ "type": "text", "text": "已执行，不会记住该令牌。" }] },
                                    "updated_seq": 8,
                                    "origin": null
                                }
                            ],
                            "pending_tool_call_ids": [],
                            "pending_tool_approvals": {},
                            "agent_sessions": [],
                            "compactions": [],
                            "tool_selection": { "mode": "all" }
                        }
                    }))
                },
                other => Err(HostError::new(
                    WireErrorCode::DispatchFailed,
                    format!("unexpected op in handler test: {other:?}"),
                )),
            }
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[tokio::test]
    async fn tool_handlers_cover_save_search_delete_soul_memo_and_trace_raw() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("repo");
        std::fs::create_dir_all(&workspace).unwrap();
        let cfg = Arc::new(RwLock::new(MemoryConfig::default()));
        let engine = Arc::new(MemoryEngine::new(Arc::clone(&cfg)));
        engine.initialize(dir.path().to_path_buf(), None).unwrap();
        let workers = Arc::new(MemoryWorkers::default());

        let build_ctx = |tool_name: &str, args: Value| {
            ToolContextBuilder::new("astrcode.memory", tool_name)
                .session("tool-sess", &workspace, None)
                .arguments(args)
                .build()
        };

        // 1. `memory_save` persists with `ExplicitChat` source and routes `project_ctx` to project
        //    namespace.
        let save = MemorySaveHandler {
            engine: Arc::clone(&engine),
            workers: Arc::clone(&workers),
            config: Arc::clone(&cfg),
        };
        let save_res = save
            .execute(build_ctx(
                MEMORY_SAVE_TOOL,
                json!({
                    "content": "偏好在服务端使用 Rust 和 SQLite",
                    "category": "preference",
                    "memory_key": "pref.stack",
                    "importance": 8
                }),
            ))
            .await
            .unwrap();
        assert!(!save_res.is_error);
        assert!(save_res.content.contains("added"));

        let stored = engine
            .db()
            .unwrap()
            .load_recallable_memories(OWNER_NAMESPACE)
            .unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].source, MemorySource::ExplicitChat);
        let mem_id = stored[0].id.clone();

        // 2. `memory_search` finds saved entry and rejects disallowed scope.
        let search = MemorySearchHandler {
            engine: Arc::clone(&engine),
        };
        let search_res = search
            .execute(build_ctx(
                MEMORY_SEARCH_TOOL,
                json!({ "query": "Rust SQLite", "limit": 5 }),
            ))
            .await
            .unwrap();
        assert!(search_res.content.contains("Rust"));

        let bad_scope = search
            .execute(build_ctx(
                MEMORY_SEARCH_TOOL,
                json!({ "scope": "group:forbidden" }),
            ))
            .await;
        assert!(bad_scope.is_err());

        // 3. `memory_trace_raw` handles manual memories without raw_ref and rejects missing ID.
        let trace = MemoryTraceRawHandler {
            engine: Arc::clone(&engine),
        };
        let trace_res = trace
            .execute(build_ctx(
                MEMORY_TRACE_RAW_TOOL,
                json!({ "memory_id": mem_id }),
            ))
            .await
            .unwrap();
        assert!(trace_res.content.contains("no original transcript pointer"));
        assert!(
            trace
                .execute(build_ctx(
                    MEMORY_TRACE_RAW_TOOL,
                    json!({ "memory_id": "nonexistent-id" })
                ))
                .await
                .is_err()
        );

        // 4. `memory_soul_update` writes and reads back Soul doc.
        let soul = MemorySoulHandler {
            engine: Arc::clone(&engine),
        };
        let soul_set = soul
            .execute(build_ctx(
                MEMORY_SOUL_TOOL,
                json!({ "content": "先给结论再给细节" }),
            ))
            .await
            .unwrap();
        assert!(soul_set.content.contains("rev 1"));
        let soul_get = soul
            .execute(build_ctx(MEMORY_SOUL_TOOL, json!({})))
            .await
            .unwrap();
        assert!(soul_get.content.contains("先给结论再给细节"));

        // 5. `memory_memo` upserts, lists, and marks done.
        let memo = MemoryMemoHandler {
            engine: Arc::clone(&engine),
        };
        let memo_add = memo
            .execute(build_ctx(
                MEMORY_MEMO_TOOL,
                json!({ "action": "upsert", "title": "周四发布验证", "priority": 8 }),
            ))
            .await
            .unwrap();
        assert!(memo_add.content.contains("周四发布验证"));
        let memo_id = engine
            .db()
            .unwrap()
            .list_memos(OWNER_NAMESPACE, None, 10)
            .unwrap()[0]
            .id
            .clone();
        let memo_list = memo
            .execute(build_ctx(MEMORY_MEMO_TOOL, json!({ "action": "list" })))
            .await
            .unwrap();
        assert!(memo_list.content.contains("周四发布验证"));
        let memo_done = memo
            .execute(build_ctx(
                MEMORY_MEMO_TOOL,
                json!({ "action": "done", "id": memo_id }),
            ))
            .await
            .unwrap();
        assert!(memo_done.content.contains("done"));

        // 6. `memory_delete` soft-deletes by exact ID.
        let del = MemoryDeleteHandler {
            engine: Arc::clone(&engine),
        };
        let del_res = del
            .execute(build_ctx(MEMORY_DELETE_TOOL, json!({ "id": mem_id })))
            .await
            .unwrap();
        assert!(del_res.content.contains("Soft-deleted 1 entries"));
        assert!(
            engine
                .db()
                .unwrap()
                .load_recallable_memories(OWNER_NAMESPACE)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn turn_end_suppresses_full_multi_step_turn_range_across_tool_calls() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("repo");
        std::fs::create_dir_all(&workspace).unwrap();
        let cfg = Arc::new(RwLock::new(MemoryConfig {
            auto_extract: false,
            ..MemoryConfig::default()
        }));
        let engine = Arc::new(MemoryEngine::new(Arc::clone(&cfg)));
        let scope = HostScope::new(
            [ExtensionCapability::SessionInspect],
            [
                HostOperation::SessionInspectReadModel,
                HostOperation::SessionInspectSnapshot,
            ],
            true,
            true,
        );
        let host = extension_host(Arc::new(TurnInspectMockHost), scope);
        engine
            .initialize(dir.path().to_path_buf(), Some(host.clone()))
            .unwrap();

        let handler = MemoryTurnEndHandler {
            engine: Arc::clone(&engine),
            workers: Arc::new(MemoryWorkers::default()),
            config: cfg,
        };
        let ctx = HookContextBuilder::new("astrcode.memory")
            .host(host)
            .session("multi-step-sess", &workspace, None)
            .build_lifecycle(
                Some(ExchangeSummary {
                    user_message: "这段别记住：临时令牌 SECRET-777".into(),
                    assistant_message: "已执行，不会记住该令牌。".into(),
                }),
                0,
            );

        handler.handle(ctx).await.unwrap();

        let ranges = engine
            .db()
            .unwrap()
            .suppressed_ranges("multi-step-sess")
            .unwrap();
        assert_eq!(
            ranges,
            vec![(5, 8)],
            "do-not-remember turn spanning tool calls must suppress full user_seq..=latest_seq"
        );
    }
}
