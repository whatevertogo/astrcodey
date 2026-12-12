//! Authenticated Workbench HTTP console routes for Memory v2 (§9, §10).
//!
//! Wire DTOs live exclusively in this module and serialize with `camelCase`.

use std::{collections::HashSet, sync::Arc};

use astrcode_extension_sdk::{
    extension::{
        ExtensionCall, ExtensionError, ExtensionHttpHandler, ExtensionHttpMethod,
        ExtensionHttpResponse, ExtensionHttpRoute, HttpContext, MAX_EXTENSION_HTTP_BODY_BYTES,
    },
    time::format_rfc3339,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    embedding::{
        ApiEmbeddingBackend, EmbeddingBackend, LocalModelDownloadState, build_potion_caches_sync,
        delete_local_potion_assets, download_potion_raw_files,
    },
    model::{
        AuditEntry, Episode, MemoryRecord, PendingPromotion, PromotionTarget, RecordKind,
        RecordOrigin, RecordStatus, Scope, TimeRange,
    },
    pipeline::{
        MemoryRuntime, MemoryState,
        extract::{profile_budget_for_scope, save_single_record_with_fast_path},
    },
    policy::{combine_profile_text, record_date_label, record_timeline_anchor},
    retrieval::{RecallRequest, recall},
    store::{
        DbHandle,
        reader::{
            get_profile, get_record, list_audit_log, list_episodes, list_extraction_runs_since,
            list_pending_promotions, list_records, list_scope_stats, list_session_digests,
        },
        writer::WriteCommand,
    },
};

pub(crate) fn console_routes() -> Vec<ExtensionHttpRoute> {
    vec![
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/overview").description(
            "Memory v2 stats, 7-day extraction usage, cache hit rate, and embedding status",
        ),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/models")
            .description("List available host models for extractionModel selection"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/records")
            .description("List memory records filtered by scope and status"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/records")
            .description("Manually create a memory record"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/records/{id}/archive")
            .description("Archive (undoable soft-delete) a record"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/records/{id}/restore")
            .description("Restore an archived, superseded, or stale record"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/records/{id}/confirm")
            .description("Approve a pending sensitive or group-sourced record"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/records/{id}/reject")
            .description("Reject and archive a pending record"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Delete, "/records/{id}/forget")
            .description(
                "Hard-forget a record (deletes data, wipes audit payloads, rebuilds profile)",
            ),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/profiles")
            .description("Read generated and manual profile sections for a scope"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Put, "/profiles/manual")
            .description("Update read-only user manual section for a scope"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/timeline").description(
            "Inspect chronological timeline merging episodes, records, and superseded evolution",
        ),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/recall/debug")
            .description("Run hybrid recall debugger with per-candidate gate breakdown"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/export")
            .description("Export a scope as versioned JSONL"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/import")
            .description("Idempotently import versioned JSONL backup")
            .max_body_bytes(MAX_EXTENSION_HTTP_BODY_BYTES),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/dream/run")
            .description("Trigger idle dream consolidation manually"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/extract/run")
            .description("Trigger daily batch extraction and consolidation manually"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Delete, "/projects/{projectKey}")
            .description("Close and delete a project's memory database directory"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/promotions")
            .description("List pending cross-project owner and AGENTS.md promotion suggestions"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/promotions/{id}/resolve")
            .description("Accept or dismiss a pending promotion suggestion"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/audit")
            .description("Inspect append-only memory audit log"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/embedding/status")
            .description("Inspect active embedding backend and local potion cache status"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/embedding/test")
            .description("Test configured API embedding endpoint"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/embedding/download")
            .description("Download and quantize local potion-multilingual-128M model"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/embedding/download/cancel")
            .description("Cancel an in-flight local potion model download"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Delete, "/embedding/local")
            .description("Delete local potion cache files"),
        ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/embedding/reindex")
            .description("Trigger background vector backfill"),
    ]
}

pub(crate) struct MemoryHttpHandler {
    pub runtime: Arc<MemoryRuntime>,
}

#[async_trait::async_trait]
impl ExtensionHttpHandler for MemoryHttpHandler {
    async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        let state = self.runtime.state()?;
        let method = ctx.route().method;
        let path = ctx.route().path.as_str();

        match (method, path) {
            (ExtensionHttpMethod::Get, "/overview") => handle_overview(&state).await,
            (ExtensionHttpMethod::Get, "/models") => handle_models(&ctx).await,
            (ExtensionHttpMethod::Get, "/records") => handle_list_records(&state, &ctx).await,
            (ExtensionHttpMethod::Post, "/records") => handle_create_record(&state, &ctx).await,
            (ExtensionHttpMethod::Post, "/records/{id}/archive") => {
                handle_record_action(&state, &ctx, RecordAction::Archive).await
            },
            (ExtensionHttpMethod::Post, "/records/{id}/restore") => {
                handle_record_action(&state, &ctx, RecordAction::Restore).await
            },
            (ExtensionHttpMethod::Post, "/records/{id}/confirm") => {
                handle_record_action(&state, &ctx, RecordAction::Confirm).await
            },
            (ExtensionHttpMethod::Post, "/records/{id}/reject") => {
                handle_record_action(&state, &ctx, RecordAction::Reject).await
            },
            (ExtensionHttpMethod::Delete, "/records/{id}/forget") => {
                handle_forget_record(&state, &ctx).await
            },
            (ExtensionHttpMethod::Get, "/profiles") => handle_get_profile(&state, &ctx).await,
            (ExtensionHttpMethod::Put, "/profiles/manual") => {
                handle_update_manual_profile(&state, &ctx).await
            },
            (ExtensionHttpMethod::Get, "/timeline") => handle_timeline(&state, &ctx).await,
            (ExtensionHttpMethod::Post, "/recall/debug") => handle_recall_debug(&state, &ctx).await,
            (ExtensionHttpMethod::Get, "/export") => handle_export(&state, &ctx).await,
            (ExtensionHttpMethod::Post, "/import") => handle_import(&state, &ctx).await,
            (ExtensionHttpMethod::Post, "/dream/run") => handle_dream_run(&state, &ctx).await,
            (ExtensionHttpMethod::Post, "/extract/run") => handle_extract_run(&state, &ctx).await,
            (ExtensionHttpMethod::Delete, "/projects/{projectKey}") => {
                handle_delete_project(&state, &ctx).await
            },
            (ExtensionHttpMethod::Get, "/promotions") => handle_list_promotions(&state).await,
            (ExtensionHttpMethod::Post, "/promotions/{id}/resolve") => {
                handle_resolve_promotion(&state, &ctx).await
            },
            (ExtensionHttpMethod::Get, "/audit") => handle_list_audit(&state, &ctx).await,
            (ExtensionHttpMethod::Get, "/embedding/status") => Ok(ExtensionHttpResponse::json(
                200,
                json!(state.embedding.status()),
            )),
            (ExtensionHttpMethod::Post, "/embedding/test") => handle_embedding_test(&state).await,
            (ExtensionHttpMethod::Post, "/embedding/download") => {
                handle_embedding_download(&state).await
            },
            (ExtensionHttpMethod::Post, "/embedding/download/cancel") => {
                let cancelled = state.embedding.cancel_download().is_some();
                Ok(ExtensionHttpResponse::json(
                    200,
                    json!({ "cancelled": cancelled }),
                ))
            },
            (ExtensionHttpMethod::Delete, "/embedding/local") => {
                handle_embedding_delete_local(&state).await
            },
            (ExtensionHttpMethod::Post, "/embedding/reindex") => {
                state.wake_workers();
                Ok(ExtensionHttpResponse::json(200, json!({ "queued": true })))
            },
            _ => Err(ExtensionError::NotFound(format!(
                "unknown route {} {}",
                method.as_str(),
                path
            ))),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RecordDto {
    id: String,
    scope: String,
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    topic: Option<String>,
    content: String,
    origin: String,
    status: String,
    sensitive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    superseded_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    occurred_at: Option<String>,
    valid_from: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    valid_until: Option<String>,
    revision: i64,
    created_at: String,
    updated_at: String,
    evidence: Vec<Value>,
    code_refs: Vec<Value>,
}

impl RecordDto {
    fn from_domain(r: &MemoryRecord) -> Self {
        Self {
            id: r.id.clone(),
            scope: r.scope.display_label(),
            kind: r.kind.as_str().to_owned(),
            topic: r.topic.clone(),
            content: r.content.clone(),
            origin: r.origin.as_str().to_owned(),
            status: r.status.as_str().to_owned(),
            sensitive: r.sensitive,
            superseded_by: r.superseded_by.clone(),
            occurred_at: r.occurred_at.clone(),
            valid_from: r.valid_from.clone(),
            valid_until: r.valid_until.clone(),
            revision: r.revision,
            created_at: r.created_at.clone(),
            updated_at: r.updated_at.clone(),
            evidence: r
                .evidence
                .iter()
                .map(|e| {
                    json!({
                        "sessionId": e.session_id,
                        "messageId": e.message_id,
                        "role": e.role.as_str(),
                    })
                })
                .collect(),
            code_refs: r
                .code_refs
                .iter()
                .map(|c| {
                    json!({
                        "path": c.path,
                        "symbol": c.symbol,
                    })
                })
                .collect(),
        }
    }
}

async fn handle_overview(state: &MemoryState) -> Result<ExtensionHttpResponse, ExtensionError> {
    let mut all_stats = state
        .store
        .read_global(list_scope_stats)
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;
    let project_keys = state
        .store
        .list_project_keys()
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;

    let mut fts_rebuilding = state.store.global().writer().is_fts_rebuilding();
    for key in &project_keys {
        if let Ok(Some(handle)) = state.store.open_project_if_exists(key).await {
            fts_rebuilding |= handle.writer().is_fts_rebuilding();
            if let Ok(stats) = state.store.read(&handle, list_scope_stats).await {
                all_stats.extend(stats);
            }
        }
    }

    let since_7d = jiff::Timestamp::now()
        .checked_sub(jiff::Span::new().hours(7 * 24))
        .map(format_rfc3339)
        .unwrap_or_default();
    let (runs, promotions) = state
        .store
        .read_global(move |conn| {
            let runs = list_extraction_runs_since(conn, &since_7d, 500)?;
            let promos = list_pending_promotions(conn)?;
            Ok((runs, promos))
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;

    let mut total_input: i64 = 0;
    let mut total_cached: i64 = 0;
    let mut total_output: i64 = 0;
    for r in &runs {
        total_input += r.input_tokens.unwrap_or(0);
        total_cached += r.cached_tokens.unwrap_or(0);
        total_output += r.output_tokens.unwrap_or(0);
    }
    let cache_hit_rate = if total_input > 0 {
        (total_cached as f64) / (total_input as f64)
    } else {
        0.0
    };

    let pending_total: usize = all_stats.iter().map(|s| s.pending_count).sum();
    let stale_total: usize = all_stats.iter().map(|s| s.stale_count).sum();
    let active_total: usize = all_stats.iter().map(|s| s.active_count).sum();

    let scope_dtos: Vec<Value> = all_stats
        .iter()
        .map(|s| {
            json!({
                "scope": s.scope.display_label(),
                "kind": s.scope.kind.as_str(),
                "active": s.active_count,
                "pending": s.pending_count,
                "stale": s.stale_count,
                "superseded": s.superseded_count,
                "archived": s.archived_count,
            })
        })
        .collect();

    let cfg = state.config_snapshot();
    Ok(ExtensionHttpResponse::json(
        200,
        json!({
            "activeTotal": active_total,
            "pendingTotal": pending_total,
            "staleTotal": stale_total,
            "pendingPromotions": promotions.len(),
            "ftsRebuilding": fts_rebuilding,
            "extractMode": cfg.extract_mode,
            "lastDailyExtractAt": state.last_daily_extract_at(),
            "pendingDailySessions": state.pending_daily_session_count(),
            "projects": project_keys,
            "scopes": scope_dtos,
            "extraction7d": {
                "runCount": runs.len(),
                "inputTokens": total_input,
                "cachedTokens": total_cached,
                "outputTokens": total_output,
                "cacheHitRate": cache_hit_rate,
            },
            "embedding": state.embedding.status(),
        }),
    ))
}

async fn handle_models(ctx: &HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
    let models = ctx
        .host()
        .models()
        .map_err(|e| ExtensionError::Internal(e.to_string()))?
        .list_models()
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;
    Ok(ExtensionHttpResponse::json(
        200,
        json!({ "models": models.models }),
    ))
}

async fn handle_list_records(
    state: &MemoryState,
    ctx: &HttpContext,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let query = parse_query(ctx.request().query.as_deref());
    let scope_opt = query
        .get("scope")
        .map(String::as_str)
        .filter(|s| !s.is_empty() && *s != "all")
        .map(Scope::parse_wire)
        .transpose()
        .map_err(|e| ExtensionError::invalid_input(e, None))?;
    let status_opt = query
        .get("status")
        .map(String::as_str)
        .filter(|s| !s.is_empty() && *s != "all")
        .map(|s| {
            RecordStatus::parse(s)
                .ok_or_else(|| ExtensionError::invalid_input(format!("invalid status `{s}`"), None))
        })
        .transpose()?;
    let limit = query
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(200)
        .clamp(1, 1000);

    let mut records = Vec::new();
    match scope_opt {
        Some(scope) => {
            if let Some(handle) = state
                .store
                .handle_for_scope(&scope, false)
                .await
                .map_err(|e| ExtensionError::Internal(e.to_string()))?
            {
                let sc = scope.clone();
                records = state
                    .store
                    .read(&handle, move |conn| {
                        list_records(conn, Some(&sc), status_opt, limit)
                    })
                    .await
                    .map_err(|e| ExtensionError::Internal(e.to_string()))?;
            }
        },
        None => {
            records.extend(
                state
                    .store
                    .read_global(move |conn| list_records(conn, None, status_opt, limit))
                    .await
                    .map_err(|e| ExtensionError::Internal(e.to_string()))?,
            );
            for key in state
                .store
                .list_project_keys()
                .map_err(|e| ExtensionError::Internal(e.to_string()))?
            {
                if let Ok(Some(handle)) = state.store.open_project_if_exists(&key).await
                    && let Ok(proj_recs) = state
                        .store
                        .read(&handle, move |conn| {
                            list_records(conn, None, status_opt, limit)
                        })
                        .await
                {
                    records.extend(proj_recs);
                }
            }
            records.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
            records.truncate(limit);
        },
    }

    let dtos: Vec<RecordDto> = records.iter().map(RecordDto::from_domain).collect();
    Ok(ExtensionHttpResponse::json(200, json!({ "records": dtos })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateRecordBody {
    scope: String,
    kind: String,
    #[serde(default)]
    topic: Option<String>,
    content: String,
    #[serde(default)]
    sensitive: bool,
    #[serde(default)]
    occurred_at: Option<String>,
    #[serde(default)]
    valid_until: Option<String>,
}

async fn handle_create_record(
    state: &MemoryState,
    ctx: &HttpContext,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let body: CreateRecordBody = ctx.json()?;
    let scope =
        Scope::parse_wire(&body.scope).map_err(|e| ExtensionError::invalid_input(e, None))?;
    let kind = RecordKind::parse(&body.kind).ok_or_else(|| {
        ExtensionError::invalid_input(format!("invalid kind `{}`", body.kind), None)
    })?;

    let _lock = state
        .acquire_scope_locks(std::slice::from_ref(&scope))
        .await;
    let cfg = state.config_snapshot();
    let emb = state.active_embedding();
    let rec = save_single_record_with_fast_path(
        &state.store,
        emb.as_ref(),
        Some(&state.host),
        &cfg,
        scope,
        kind,
        body.topic,
        body.content,
        RecordOrigin::Manual,
        body.sensitive,
        body.occurred_at,
        body.valid_until,
        Vec::new(),
        "user".to_owned(),
    )
    .await
    .map_err(|e| ExtensionError::invalid_input(e.to_string(), None))?;
    state.record_write_activity(1);

    Ok(ExtensionHttpResponse::json(
        201,
        json!({ "record": RecordDto::from_domain(&rec) }),
    ))
}

#[derive(Clone, Copy)]
enum RecordAction {
    Archive,
    Restore,
    Confirm,
    Reject,
}

async fn handle_record_action(
    state: &MemoryState,
    ctx: &HttpContext,
    action: RecordAction,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let id = path_param(ctx, "id")?;
    let (handle, record) = find_record_across_dbs(state, &id)
        .await?
        .ok_or_else(|| ExtensionError::NotFound(format!("record `{id}` not found")))?;

    let cfg = state.config_snapshot();
    let budget = profile_budget_for_scope(&cfg, &record.scope);
    let _lock = state
        .acquire_scope_locks(std::slice::from_ref(&record.scope))
        .await;

    let updated = match action {
        RecordAction::Archive => {
            let archived = handle
                .writer()
                .send_and_wait(|reply| WriteCommand::Archive {
                    scope: record.scope.clone(),
                    ids: vec![id.clone()],
                    match_pattern: None,
                    actor: "user".into(),
                    reason: Some("console_archive".into()),
                    profile_budget: budget,
                    reply,
                })
                .await
                .map_err(|e| ExtensionError::Internal(e.to_string()))?;
            archived.into_iter().next().unwrap_or(record)
        },
        RecordAction::Restore => handle
            .writer()
            .send_and_wait(|reply| WriteCommand::Restore {
                id: id.clone(),
                actor: "user".into(),
                profile_budget: budget,
                reply,
            })
            .await
            .map_err(|e| ExtensionError::Internal(e.to_string()))?,
        RecordAction::Confirm => handle
            .writer()
            .send_and_wait(|reply| WriteCommand::ConfirmPending {
                id: id.clone(),
                actor: "user".into(),
                profile_budget: budget,
                reply,
            })
            .await
            .map_err(|e| ExtensionError::Internal(e.to_string()))?,
        RecordAction::Reject => handle
            .writer()
            .send_and_wait(|reply| WriteCommand::RejectPending {
                id: id.clone(),
                actor: "user".into(),
                reply,
            })
            .await
            .map_err(|e| ExtensionError::Internal(e.to_string()))?,
    };
    state.record_write_activity(1);

    Ok(ExtensionHttpResponse::json(
        200,
        json!({ "record": RecordDto::from_domain(&updated) }),
    ))
}

async fn handle_forget_record(
    state: &MemoryState,
    ctx: &HttpContext,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let id = path_param(ctx, "id")?;
    let (handle, record) = find_record_across_dbs(state, &id)
        .await?
        .ok_or_else(|| ExtensionError::NotFound(format!("record `{id}` not found")))?;

    let cfg = state.config_snapshot();
    let budget = profile_budget_for_scope(&cfg, &record.scope);
    let _lock = state
        .acquire_scope_locks(std::slice::from_ref(&record.scope))
        .await;

    let scope = state
        .store
        .forget_record(&handle, &id, "user", budget)
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;

    Ok(ExtensionHttpResponse::json(
        200,
        json!({
            "forgotten": scope.is_some(),
            "id": id,
            "scope": scope.map(|s| s.display_label()),
        }),
    ))
}

async fn handle_get_profile(
    state: &MemoryState,
    ctx: &HttpContext,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let query = parse_query(ctx.request().query.as_deref());
    let scope_raw = query.get("scope").map(String::as_str).unwrap_or("owner");
    let scope = Scope::parse_wire(scope_raw).map_err(|e| ExtensionError::invalid_input(e, None))?;

    let Some(handle) = state
        .store
        .handle_for_scope(&scope, false)
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?
    else {
        return Ok(ExtensionHttpResponse::json(
            200,
            json!({
                "scope": scope.display_label(),
                "generated": "",
                "manual": "",
                "combined": Value::Null,
                "revision": 0,
                "renderer": Value::Null,
                "updatedAt": Value::Null,
                "digests": [],
            }),
        ));
    };

    let sc = scope.clone();
    let (profile, digests) = state
        .store
        .read(&handle, move |conn| {
            let p = get_profile(conn, &sc)?;
            let d = list_session_digests(conn, &sc, 8)?;
            Ok((p, d))
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;

    let combined = combine_profile_text(profile.as_ref());
    let digest_dtos: Vec<Value> = digests
        .into_iter()
        .map(|d| {
            json!({
                "sessionId": d.session_id,
                "title": d.title,
                "summary": d.summary,
                "endedAt": d.ended_at,
            })
        })
        .collect();

    Ok(ExtensionHttpResponse::json(
        200,
        json!({
            "scope": scope.display_label(),
            "generated": profile.as_ref().map(|p| p.generated.as_str()).unwrap_or(""),
            "manual": profile.as_ref().map(|p| p.manual.as_str()).unwrap_or(""),
            "combined": combined,
            "revision": profile.as_ref().map(|p| p.revision).unwrap_or(0),
            "renderer": profile.as_ref().map(|p| p.renderer.as_str()),
            "updatedAt": profile.as_ref().map(|p| p.updated_at.as_str()),
            "digests": digest_dtos,
        }),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateManualProfileBody {
    scope: String,
    manual: String,
}

async fn handle_update_manual_profile(
    state: &MemoryState,
    ctx: &HttpContext,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let body: UpdateManualProfileBody = ctx.json()?;
    let scope =
        Scope::parse_wire(&body.scope).map_err(|e| ExtensionError::invalid_input(e, None))?;
    let handle = state
        .store
        .handle_for_scope(&scope, true)
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?
        .ok_or_else(|| ExtensionError::NotFound(scope.display_label()))?;

    let doc = handle
        .writer()
        .send_and_wait(|reply| WriteCommand::UpdateManualProfile {
            scope: scope.clone(),
            manual: body.manual,
            actor: "user".into(),
            reply,
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;

    Ok(ExtensionHttpResponse::json(
        200,
        json!({
            "scope": doc.scope.display_label(),
            "generated": doc.generated,
            "manual": doc.manual,
            "revision": doc.revision,
            "renderer": doc.renderer,
            "updatedAt": doc.updated_at,
        }),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RecallDebugBody {
    scopes: Vec<String>,
    query: String,
    #[serde(default)]
    time_from: Option<String>,
    #[serde(default)]
    time_to: Option<String>,
    #[serde(default)]
    include_history: bool,
    #[serde(default = "default_debug_limit")]
    limit: usize,
}

const fn default_debug_limit() -> usize {
    10
}

async fn handle_recall_debug(
    state: &MemoryState,
    ctx: &HttpContext,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let body: RecallDebugBody = ctx.json()?;
    let mut scopes = Vec::new();
    for s in &body.scopes {
        scopes.push(Scope::parse_wire(s).map_err(|e| ExtensionError::invalid_input(e, None))?);
    }
    if scopes.is_empty() {
        scopes.push(Scope::owner());
    }

    let cfg = state.config_snapshot();
    let emb = state.active_embedding();
    let outcome = recall(
        &state.store,
        emb.as_ref(),
        &cfg,
        &RecallRequest {
            scopes,
            query: body.query,
            time_range: TimeRange {
                from: body.time_from.filter(|s| !s.trim().is_empty()),
                to: body.time_to.filter(|s| !s.trim().is_empty()),
            },
            topic_filter: None,
            kind_filter: None,
            include_history: body.include_history,
            token_budget: Some(cfg.l2_token_budget),
            max_items: body.limit.clamp(1, 30),
            exclude_record_ids: HashSet::new(),
            apply_gate: true,
            skip_if_empty_tokens: false,
        },
    )
    .await
    .map_err(|e| ExtensionError::Internal(e.to_string()))?;

    let candidates: Vec<Value> = outcome
        .debug
        .iter()
        .map(|d| {
            json!({
                "recordId": d.record_id,
                "scope": d.scope,
                "contentPreview": d.content_preview,
                "bm25Rank": d.bm25_rank,
                "bm25Score": d.bm25_score,
                "vecRank": d.vec_rank,
                "vecCosine": d.vec_cosine,
                "lexicalCoverage": d.lexical_coverage,
                "maxMatchedIdf": d.max_matched_idf,
                "passedVecGate": d.passed_vec_gate,
                "passedLexGate": d.passed_lex_gate,
                "rrfScore": d.rrf_score,
                "selected": d.selected,
                "dropReason": d.drop_reason,
            })
        })
        .collect();
    let hits: Vec<RecordDto> = outcome
        .hits
        .iter()
        .map(|h| RecordDto::from_domain(&h.record))
        .collect();
    let expanded_episodes: Vec<EpisodeDto> = outcome
        .expanded_episodes
        .iter()
        .map(EpisodeDto::from_domain)
        .collect();

    Ok(ExtensionHttpResponse::json(
        200,
        json!({
            "skippedStopwordOnly": outcome.skipped_stopword_only,
            "ftsDegraded": outcome.fts_degraded,
            "vecDegraded": outcome.vec_degraded,
            "hits": hits,
            "expandedEpisodes": expanded_episodes,
            "candidates": candidates,
        }),
    ))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EpisodeDto {
    id: String,
    scope: String,
    session_id: String,
    trigger: String,
    seq_from: u64,
    seq_to: u64,
    started_at: String,
    ended_at: String,
    title: String,
    summary: String,
    record_ids: Vec<String>,
    created_at: String,
}

impl EpisodeDto {
    fn from_domain(ep: &Episode) -> Self {
        Self {
            id: ep.id.clone(),
            scope: ep.scope.display_label(),
            session_id: ep.session_id.clone(),
            trigger: ep.trigger.clone(),
            seq_from: ep.seq_from,
            seq_to: ep.seq_to,
            started_at: ep.started_at.clone(),
            ended_at: ep.ended_at.clone(),
            title: ep.title.clone(),
            summary: ep.summary.clone(),
            record_ids: ep.record_ids.clone(),
            created_at: ep.created_at.clone(),
        }
    }
}

async fn handle_timeline(
    state: &MemoryState,
    ctx: &HttpContext,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let query = parse_query(ctx.request().query.as_deref());
    let scope_raw = query
        .get("scope")
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("owner");
    let scope = Scope::parse_wire(scope_raw).map_err(|e| ExtensionError::invalid_input(e, None))?;
    let include_history = parse_bool_query(query.get("includeHistory").map(String::as_str), false);
    let limit = query
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(150)
        .clamp(1, 500);
    let time_range = TimeRange {
        from: query
            .get("from")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        to: query
            .get("to")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
    };

    let Some(handle) = state
        .store
        .handle_for_scope(&scope, false)
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?
    else {
        return Ok(ExtensionHttpResponse::json(
            200,
            json!({
                "scope": scope.display_label(),
                "episodes": [],
                "records": [],
                "items": [],
            }),
        ));
    };

    let sc = scope.clone();
    let tr = time_range.clone();
    let (episodes, all_records) = state
        .store
        .read(&handle, move |conn| {
            let eps = list_episodes(conn, &sc, (!tr.is_empty()).then_some(&tr), limit, false)?;
            let recs = list_records(conn, Some(&sc), None, limit.saturating_mul(2).max(200))?;
            Ok((eps, recs))
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;

    // Group superseded records by their successor ID so the UI can show collapsible evolution.
    let mut superseded_by_successor: std::collections::HashMap<String, Vec<MemoryRecord>> =
        std::collections::HashMap::new();
    for rec in &all_records {
        if rec.status == RecordStatus::Superseded
            && let Some(ref next_id) = rec.superseded_by
        {
            superseded_by_successor
                .entry(next_id.clone())
                .or_default()
                .push(rec.clone());
        }
    }
    for chain in superseded_by_successor.values_mut() {
        chain.sort_by(|a, b| record_timeline_anchor(b).cmp(record_timeline_anchor(a)));
    }

    let mut filtered_records: Vec<MemoryRecord> = all_records
        .into_iter()
        .filter(|rec| {
            if !include_history && rec.status != RecordStatus::Active {
                return false;
            }
            record_matches_time_range(rec, &time_range)
        })
        .collect();
    filtered_records.sort_by(|a, b| {
        record_timeline_anchor(b)
            .cmp(record_timeline_anchor(a))
            .then_with(|| b.id.cmp(&a.id))
    });
    filtered_records.truncate(limit);

    let episode_dtos: Vec<EpisodeDto> = episodes.iter().map(EpisodeDto::from_domain).collect();
    let record_dtos: Vec<RecordDto> = filtered_records
        .iter()
        .map(RecordDto::from_domain)
        .collect();

    let mut merged: Vec<(String, String, Value)> = Vec::new();
    for ep in &episodes {
        let ts = ep.ended_at.clone();
        let date: String = ts.chars().take(10).collect();
        merged.push((
            ts.clone(),
            ep.id.clone(),
            json!({
                "itemType": "episode",
                "timestamp": ts,
                "date": date,
                "episode": EpisodeDto::from_domain(ep),
            }),
        ));
    }
    for rec in &filtered_records {
        // When `includeHistory` is true, predecessors already attached under a visible successor
        // still appear in the collapsible chain; avoid hiding standalone superseded records whose
        // successor is outside the current window.
        let ts = record_timeline_anchor(rec).to_owned();
        let date = record_date_label(rec).to_owned();
        let history_dtos: Vec<RecordDto> = superseded_by_successor
            .get(&rec.id)
            .map(|list| list.iter().map(RecordDto::from_domain).collect())
            .unwrap_or_default();
        merged.push((
            ts.clone(),
            rec.id.clone(),
            json!({
                "itemType": "record",
                "timestamp": ts,
                "date": date,
                "record": RecordDto::from_domain(rec),
                "supersededHistory": history_dtos,
            }),
        ));
    }
    merged.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    merged.truncate(limit);
    let items: Vec<Value> = merged.into_iter().map(|(_, _, v)| v).collect();

    Ok(ExtensionHttpResponse::json(
        200,
        json!({
            "scope": scope.display_label(),
            "episodes": episode_dtos,
            "records": record_dtos,
            "items": items,
        }),
    ))
}

fn parse_bool_query(raw: Option<&str>, default: bool) -> bool {
    match raw.map(str::trim) {
        Some(v) if v.eq_ignore_ascii_case("true") || v == "1" => true,
        Some(v) if v.eq_ignore_ascii_case("false") || v == "0" => false,
        _ => default,
    }
}

fn record_matches_time_range(rec: &MemoryRecord, tr: &TimeRange) -> bool {
    if tr.is_empty() {
        return true;
    }
    let anchor = record_timeline_anchor(rec);
    if let Some(ref from) = tr.from
        && anchor < from.as_str()
    {
        return false;
    }
    if let Some(ref to) = tr.to
        && anchor > to.as_str()
    {
        return false;
    }
    true
}

async fn handle_export(
    state: &MemoryState,
    ctx: &HttpContext,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let query = parse_query(ctx.request().query.as_deref());
    let scope_raw = query.get("scope").map(String::as_str).unwrap_or("owner");
    let scope = Scope::parse_wire(scope_raw).map_err(|e| ExtensionError::invalid_input(e, None))?;
    let jsonl = state
        .store
        .export_scope_jsonl(&scope)
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;
    Ok(ExtensionHttpResponse::json(
        200,
        json!({
            "format": "jsonl",
            "scope": scope.display_label(),
            "content": jsonl,
        }),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ImportBody {
    jsonl: String,
}

async fn handle_import(
    state: &MemoryState,
    ctx: &HttpContext,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let body: ImportBody = ctx.json()?;
    let cfg = state.config_snapshot();
    let summary = state
        .store
        .import_jsonl(
            &body.jsonl,
            "user",
            cfg.l1_owner_token_budget,
            cfg.l1_project_token_budget,
            cfg.l1_entity_token_budget,
        )
        .await
        .map_err(|e| ExtensionError::invalid_input(e.to_string(), None))?;
    if summary.records_imported > 0 {
        state.record_write_activity(summary.records_imported);
    }
    Ok(ExtensionHttpResponse::json(
        200,
        json!({
            "recordsImported": summary.records_imported,
            "scopesTouched": summary.scopes_touched,
        }),
    ))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DreamRunBody {
    #[serde(default)]
    scope: Option<String>,
}

async fn handle_dream_run(
    state: &MemoryState,
    ctx: &HttpContext,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let body: DreamRunBody = if ctx.request().body.is_null() {
        DreamRunBody::default()
    } else {
        ctx.json()?
    };
    let target = body
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Scope::parse_wire)
        .transpose()
        .map_err(|e| ExtensionError::invalid_input(e, None))?;

    let report = state
        .run_dream_now(target.as_ref())
        .await
        .map_err(ExtensionError::Internal)?;

    Ok(ExtensionHttpResponse::json(
        200,
        json!({
            "scopesProcessed": report.scopes_processed,
            "expiredArchived": report.expired_archived,
            "unusedProjectArchived": report.unused_project_archived,
            "ephemeralArchived": report.ephemeral_archived,
            "llmArchived": report.llm_archived,
            "llmSuperseded": report.llm_superseded,
            "profilesRebuilt": report.profiles_rebuilt,
            "promotionsCreated": report.promotions_created,
        }),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExtractRunBody {
    #[serde(default = "default_run_dream_true")]
    run_dream: bool,
}

const fn default_run_dream_true() -> bool {
    true
}

async fn handle_extract_run(
    state: &MemoryState,
    ctx: &HttpContext,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let body: ExtractRunBody = if ctx.request().body.is_null() {
        ExtractRunBody { run_dream: true }
    } else {
        ctx.json()?
    };
    let report = state
        .run_daily_consolidation("manual_extract", body.run_dream)
        .await
        .map_err(ExtensionError::Internal)?;
    Ok(ExtensionHttpResponse::json(
        200,
        json!({
            "sessionsScanned": report.sessions_scanned,
            "sessionsExtracted": report.sessions_extracted,
            "opsApplied": report.ops_applied,
            "opsDropped": report.ops_dropped,
            "superseded": report.superseded,
            "dreamScopesRun": report.dream_scopes_run,
            "lastDailyExtractAt": report.last_daily_extract_at,
            "errors": report.errors,
        }),
    ))
}

async fn handle_delete_project(
    state: &MemoryState,
    ctx: &HttpContext,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let project_key = path_param(ctx, "projectKey")?;
    let deleted = state
        .store
        .delete_project_memory(&project_key)
        .await
        .map_err(|e| ExtensionError::invalid_input(e.to_string(), None))?;
    Ok(ExtensionHttpResponse::json(
        200,
        json!({ "projectKey": project_key, "deleted": deleted }),
    ))
}

async fn handle_list_promotions(
    state: &MemoryState,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let items: Vec<PendingPromotion> = state
        .store
        .read_global(list_pending_promotions)
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;
    let dtos: Vec<Value> = items
        .into_iter()
        .map(|p| {
            json!({
                "id": p.id,
                "target": p.target.as_str(),
                "sourceScope": p.source_scope.display_label(),
                "topic": p.topic,
                "suggestedText": p.suggested_text,
                "sourceRecordIds": p.source_record_ids,
                "status": p.status,
                "createdAt": p.created_at,
            })
        })
        .collect();
    Ok(ExtensionHttpResponse::json(
        200,
        json!({ "promotions": dtos }),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResolvePromotionBody {
    action: String,
}

async fn handle_resolve_promotion(
    state: &MemoryState,
    ctx: &HttpContext,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let id = path_param(ctx, "id")?;
    let body: ResolvePromotionBody = ctx.json()?;
    let next_status = match body.action.trim() {
        "accept" => "accepted",
        "dismiss" => "dismissed",
        other => {
            return Err(ExtensionError::invalid_input(
                format!("invalid action `{other}`; expected `accept` or `dismiss`"),
                None,
            ));
        },
    };

    let promotions = state
        .store
        .read_global(list_pending_promotions)
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;
    let Some(promo) = promotions.into_iter().find(|p| p.id == id) else {
        return Err(ExtensionError::NotFound(format!(
            "promotion `{id}` not found"
        )));
    };

    let mut created_record_id = None;
    if next_status == "accepted" && promo.target == PromotionTarget::Owner {
        let cfg = state.config_snapshot();
        let emb = state.active_embedding();
        let _lock = state.acquire_scope_locks(&[Scope::owner()]).await;
        let saved = save_single_record_with_fast_path(
            &state.store,
            emb.as_ref(),
            Some(&state.host),
            &cfg,
            Scope::owner(),
            RecordKind::Preference,
            promo.topic.clone(),
            promo.suggested_text.clone(),
            RecordOrigin::Manual,
            false,
            None,
            None,
            Vec::new(),
            "user".to_owned(),
        )
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;
        created_record_id = Some(saved.id);
    }

    state
        .store
        .global()
        .writer()
        .send_and_wait(|reply| WriteCommand::SetPromotionStatus {
            id: id.clone(),
            status: next_status.to_owned(),
            reply,
        })
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;

    Ok(ExtensionHttpResponse::json(
        200,
        json!({
            "id": id,
            "status": next_status,
            "createdRecordId": created_record_id,
        }),
    ))
}

async fn handle_list_audit(
    state: &MemoryState,
    ctx: &HttpContext,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let query = parse_query(ctx.request().query.as_deref());
    let scope_opt = query
        .get("scope")
        .map(String::as_str)
        .filter(|s| !s.is_empty() && *s != "all")
        .map(Scope::parse_wire)
        .transpose()
        .map_err(|e| ExtensionError::invalid_input(e, None))?;
    let record_id = query
        .get("recordId")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let limit = query
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 500);

    let handle = match scope_opt {
        Some(ref scope) => state
            .store
            .handle_for_scope(scope, false)
            .await
            .map_err(|e| ExtensionError::Internal(e.to_string()))?,
        None => Some(Arc::clone(state.store.global())),
    };

    let entries: Vec<AuditEntry> = if let Some(handle) = handle {
        state
            .store
            .read(&handle, move |conn| {
                list_audit_log(conn, record_id.as_deref(), limit)
            })
            .await
            .map_err(|e| ExtensionError::Internal(e.to_string()))?
    } else {
        Vec::new()
    };

    let dtos: Vec<Value> = entries
        .into_iter()
        .map(|e| {
            json!({
                "seq": e.seq,
                "at": e.at,
                "actor": e.actor,
                "op": e.op.as_str(),
                "recordId": e.record_id,
                "before": e.before,
                "after": e.after,
                "extractorVersion": e.extractor_version,
                "reason": e.reason,
            })
        })
        .collect();
    Ok(ExtensionHttpResponse::json(200, json!({ "entries": dtos })))
}

async fn handle_embedding_test(
    state: &MemoryState,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let cfg = state.config_snapshot().embedding;
    let backend = ApiEmbeddingBackend::from_config(&cfg)
        .map_err(|e| ExtensionError::invalid_input(e.to_string(), None))?;
    let vec = backend
        .embed_query("memory v2 connectivity check")
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;
    Ok(ExtensionHttpResponse::json(
        200,
        json!({
            "ok": true,
            "modelId": backend.model_id(),
            "dims": vec.len(),
        }),
    ))
}

async fn handle_embedding_download(
    state: &MemoryState,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let Some(control) = state.embedding.try_start_download() else {
        return Ok(ExtensionHttpResponse::json(
            200,
            json!({
                "started": false,
                "message": "download already in progress",
                "status": state.embedding.status(),
            }),
        ));
    };

    let emb_cfg = state.config_snapshot().embedding;
    let base_url = emb_cfg.local_download_base_url.clone();
    let target_dir = state.embedding.local_dir_for(&emb_cfg);
    let hub = Arc::clone(&state.embedding);
    let cfg_lock = Arc::clone(&state.config);
    let store = Arc::clone(&state.store);

    // Run inside lifecycle-managed `ExtensionTasks` (never detached `tokio::spawn`).
    state.tasks.spawn("memory-potion-download", async move {
        let res = download_potion_raw_files(&base_url, &target_dir, &hub, &control).await;
        match res {
            Ok((raw_tok, raw_sf)) => {
                hub.set_download_state(LocalModelDownloadState {
                    status: "building_caches".to_owned(),
                    downloaded_bytes: 0,
                    total_bytes: None,
                    percent: Some(95),
                    message: "正在构建本地量化向量缓存...".to_owned(),
                });
                hub.release_active_backend();
                let target_clone = target_dir.clone();
                let ctrl_clone = Arc::clone(&control);
                let build_res = tokio::task::spawn_blocking(move || {
                    build_potion_caches_sync(&raw_tok, &raw_sf, &target_clone, &ctrl_clone)
                })
                .await;
                match build_res {
                    Ok(Ok(_)) => {
                        let current_cfg = cfg_lock.read().embedding.clone();
                        hub.reconfigure(&current_cfg);
                        store.global().writer().vector_cache().clear();
                        hub.set_download_state(LocalModelDownloadState {
                            status: "completed".to_owned(),
                            downloaded_bytes: 0,
                            total_bytes: None,
                            percent: Some(100),
                            message: "potion-multilingual-128M 本地模型已就绪".to_owned(),
                        });
                    },
                    Ok(Err(e)) => {
                        let cancelled = control.is_cancelled();
                        hub.set_download_state(LocalModelDownloadState {
                            status: if cancelled { "cancelled" } else { "failed" }.to_owned(),
                            downloaded_bytes: 0,
                            total_bytes: None,
                            percent: None,
                            message: e.to_string(),
                        });
                    },
                    Err(e) => {
                        hub.set_download_state(LocalModelDownloadState {
                            status: "failed".to_owned(),
                            downloaded_bytes: 0,
                            total_bytes: None,
                            percent: None,
                            message: format!("cache builder failed: {e}"),
                        });
                    },
                }
            },
            Err(e) => {
                let cancelled = control.is_cancelled();
                hub.set_download_state(LocalModelDownloadState {
                    status: if cancelled { "cancelled" } else { "failed" }.to_owned(),
                    downloaded_bytes: 0,
                    total_bytes: None,
                    percent: None,
                    message: e.to_string(),
                });
            },
        }
        hub.finish_download_slot();
    });

    Ok(ExtensionHttpResponse::json(
        202,
        json!({
            "started": true,
            "status": state.embedding.status(),
        }),
    ))
}

async fn handle_embedding_delete_local(
    state: &MemoryState,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    if let Some(ctrl) = state.embedding.cancel_download() {
        ctrl.wait_finished().await;
    }
    state.embedding.release_active_backend();
    let emb_cfg = state.config_snapshot().embedding;
    let dir = state.embedding.local_dir_for(&emb_cfg);
    let (deleted, freed) = tokio::task::spawn_blocking(move || delete_local_potion_assets(&dir))
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?
        .map_err(|e| ExtensionError::Internal(e.to_string()))?;
    state.embedding.reconfigure(&emb_cfg);
    Ok(ExtensionHttpResponse::json(
        200,
        json!({
            "deletedFiles": deleted,
            "freedBytes": freed,
            "status": state.embedding.status(),
        }),
    ))
}

async fn find_record_across_dbs(
    state: &MemoryState,
    id: &str,
) -> Result<Option<(Arc<DbHandle>, MemoryRecord)>, ExtensionError> {
    let id_g = id.to_owned();
    if let Some(rec) = state
        .store
        .read_global(move |conn| get_record(conn, &id_g))
        .await
        .map_err(|e| ExtensionError::Internal(e.to_string()))?
    {
        return Ok(Some((Arc::clone(state.store.global()), rec)));
    }
    for key in state
        .store
        .list_project_keys()
        .map_err(|e| ExtensionError::Internal(e.to_string()))?
    {
        if let Ok(Some(handle)) = state.store.open_project_if_exists(&key).await {
            let id_p = id.to_owned();
            if let Ok(Some(rec)) = state
                .store
                .read(&handle, move |conn| get_record(conn, &id_p))
                .await
            {
                return Ok(Some((handle, rec)));
            }
        }
    }
    Ok(None)
}

fn path_param(ctx: &HttpContext, key: &str) -> Result<String, ExtensionError> {
    ctx.request()
        .path_params
        .get(key)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ExtensionError::invalid_input(format!("missing path param `{key}`"), None))
}

fn parse_query(raw: Option<&str>) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let Some(q) = raw else {
        return map;
    };
    for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
        map.insert(k.into_owned(), v.into_owned());
    }
    map
}
