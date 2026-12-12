//! Versioned plugin services (`memory.*@2`) with strict wire DTOs and `ServiceContext` caller ACL (§9.1).
//!
//! Deliberately omits any delete/forget service (§4.4: only the user via console/coding/owner-DM
//! may delete or forget memories).

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use astrcode_extension_sdk::{
    WireErrorCode,
    extension::{ServiceContext, ServiceHandler},
    host::HostError,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    access::{AccessController, AccessError},
    config::EXTENSION_ID,
    model::{RecordKind, RecordOrigin, Scope, ScopeKind, SurfaceKind, TimeRange},
    pipeline::{
        MemoryRuntime,
        extract::{ExtractionJob, SpeakerRole, save_single_record_with_fast_path},
    },
    policy::combine_profile_text,
    retrieval::{RecallRequest, recall},
    store::reader::{get_profile, list_session_digests},
};

pub(crate) const SVC_CONTEXT_BIND: &str = "memory.context.bind@2";
pub(crate) const SVC_RECALL: &str = "memory.recall@2";
pub(crate) const SVC_PROFILE_GET: &str = "memory.profile.get@2";
pub(crate) const SVC_INGEST: &str = "memory.ingest@2";
pub(crate) const SVC_RECORD_UPSERT: &str = "memory.record.upsert@2";

pub(crate) const ALL_V2_SERVICES: &[&str] = &[
    SVC_CONTEXT_BIND,
    SVC_RECALL,
    SVC_PROFILE_GET,
    SVC_INGEST,
    SVC_RECORD_UPSERT,
];

pub(crate) struct MemoryV2Service {
    pub key: &'static str,
    pub runtime: Arc<MemoryRuntime>,
}

#[async_trait::async_trait]
impl ServiceHandler for MemoryV2Service {
    async fn invoke(&self, ctx: ServiceContext, input: Value) -> Result<Value, HostError> {
        let state = self
            .runtime
            .state()
            .map_err(|e| HostError::new(WireErrorCode::InternalError, e.to_string()))?;
        let caller = ctx.caller_extension_id();

        match self.key {
            SVC_CONTEXT_BIND => handle_context_bind(&state, caller, input).await,
            SVC_RECALL => handle_recall(&state, caller, input).await,
            SVC_PROFILE_GET => handle_profile_get(&state, caller, input).await,
            SVC_INGEST => handle_ingest(&state, caller, input).await,
            SVC_RECORD_UPSERT => handle_record_upsert(&state, caller, input).await,
            other => Err(HostError::new(
                WireErrorCode::UnknownHandler,
                format!("unknown memory service `{other}`"),
            )),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ContextBindDto {
    session_id: String,
    surface: String,
    counterpart: String,
}

async fn handle_context_bind(
    state: &crate::pipeline::MemoryState,
    caller: &str,
    input: Value,
) -> Result<Value, HostError> {
    let req: ContextBindDto = parse_dto(input)?;
    let session_id = req.session_id.trim();
    if session_id.is_empty() {
        return Err(invalid_input("sessionId must not be empty"));
    }
    let surface = SurfaceKind::parse(&req.surface)
        .ok_or_else(|| invalid_input("surface must be `direct` or `group`"))?;
    let binding = state
        .access
        .bind_channels_context(&state.store, caller, session_id, surface, req.counterpart)
        .await
        .map_err(map_access_error)?;

    Ok(json!({
        "bound": true,
        "sessionId": binding.session_id,
        "surface": binding.surface.map(|s| s.as_str()),
        "counterpart": binding.counterpart,
    }))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TimeRangeDto {
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RecallDto {
    scopes: Vec<String>,
    query: String,
    #[serde(default = "default_recall_limit")]
    limit: usize,
    #[serde(default)]
    token_budget: Option<usize>,
    #[serde(default)]
    time_range: Option<TimeRangeDto>,
    #[serde(default)]
    include_history: bool,
}

const fn default_recall_limit() -> usize {
    8
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RecallRecordDto {
    id: String,
    scope: String,
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    topic: Option<String>,
    content: String,
    status: String,
    valid_from: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    valid_until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    occurred_at: Option<String>,
    score: f32,
}

async fn handle_recall(
    state: &crate::pipeline::MemoryState,
    caller: &str,
    input: Value,
) -> Result<Value, HostError> {
    let req: RecallDto = parse_dto(input)?;
    let mut scopes = Vec::with_capacity(req.scopes.len());
    for raw in &req.scopes {
        let scope = Scope::parse_wire(raw).map_err(invalid_input)?;
        AccessController::check_service_read(caller, &scope).map_err(map_access_error)?;
        scopes.push(scope);
    }

    let time_range = req
        .time_range
        .map(|tr| TimeRange {
            from: tr.from.filter(|s| !s.trim().is_empty()),
            to: tr.to.filter(|s| !s.trim().is_empty()),
        })
        .unwrap_or_default();

    let cfg = state.config_snapshot();
    let emb = state.active_embedding();
    let outcome = recall(
        &state.store,
        emb.as_ref(),
        &cfg,
        &RecallRequest {
            scopes,
            query: req.query,
            time_range,
            topic_filter: None,
            kind_filter: None,
            include_history: req.include_history,
            token_budget: req.token_budget,
            max_items: req.limit.clamp(1, 30),
            exclude_record_ids: HashSet::new(),
            apply_gate: true,
            skip_if_empty_tokens: true,
        },
    )
    .await
    .map_err(|e| HostError::new(WireErrorCode::InternalError, e.to_string()))?;

    let records: Vec<RecallRecordDto> = outcome
        .hits
        .into_iter()
        .map(|hit| RecallRecordDto {
            id: hit.record.id,
            scope: hit.record.scope.display_label(),
            kind: hit.record.kind.as_str().to_owned(),
            topic: hit.record.topic,
            content: hit.record.content,
            status: hit.record.status.as_str().to_owned(),
            valid_from: hit.record.valid_from,
            valid_until: hit.record.valid_until,
            occurred_at: hit.record.occurred_at,
            score: hit.score,
        })
        .collect();

    Ok(json!({
        "records": records,
        "skippedStopwordOnly": outcome.skipped_stopword_only,
        "ftsDegraded": outcome.fts_degraded,
        "vecDegraded": outcome.vec_degraded,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProfileGetDto {
    scope: String,
    #[serde(default)]
    include_digests: bool,
}

async fn handle_profile_get(
    state: &crate::pipeline::MemoryState,
    caller: &str,
    input: Value,
) -> Result<Value, HostError> {
    let req: ProfileGetDto = parse_dto(input)?;
    let scope = Scope::parse_wire(&req.scope).map_err(invalid_input)?;
    AccessController::check_service_read(caller, &scope).map_err(map_access_error)?;

    let Some(handle) = state
        .store
        .handle_for_scope(&scope, false)
        .await
        .map_err(|e| HostError::new(WireErrorCode::InternalError, e.to_string()))?
    else {
        return Ok(json!({
            "scope": scope.display_label(),
            "generated": "",
            "manual": "",
            "combined": Value::Null,
            "revision": 0,
            "renderer": Value::Null,
            "updatedAt": Value::Null,
            "digests": [],
        }));
    };

    let sc = scope.clone();
    let include_digests = req.include_digests;
    let (profile, digests) = state
        .store
        .read(&handle, move |conn| {
            let prof = get_profile(conn, &sc)?;
            let digs = if include_digests {
                list_session_digests(conn, &sc, 8)?
            } else {
                Vec::new()
            };
            Ok((prof, digs))
        })
        .await
        .map_err(|e| HostError::new(WireErrorCode::InternalError, e.to_string()))?;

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

    match profile {
        Some(p) => Ok(json!({
            "scope": p.scope.display_label(),
            "generated": p.generated,
            "manual": p.manual,
            "combined": combined,
            "revision": p.revision,
            "renderer": p.renderer,
            "updatedAt": p.updated_at,
            "digests": digest_dtos,
        })),
        None => Ok(json!({
            "scope": scope.display_label(),
            "generated": "",
            "manual": "",
            "combined": Value::Null,
            "revision": 0,
            "renderer": Value::Null,
            "updatedAt": Value::Null,
            "digests": digest_dtos,
        })),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct IngestDto {
    session_id: String,
    #[serde(default)]
    message_ids: Option<Vec<String>>,
    #[serde(default)]
    seq_from: Option<u64>,
    #[serde(default)]
    seq_to: Option<u64>,
    #[serde(default)]
    speakers: HashMap<String, String>,
    target_scopes: Vec<String>,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    surface: Option<String>,
    #[serde(default)]
    async_mode: bool,
}

async fn handle_ingest(
    state: &crate::pipeline::MemoryState,
    caller: &str,
    input: Value,
) -> Result<Value, HostError> {
    let req: IngestDto = parse_dto(input)?;
    let session_id = req.session_id.trim();
    if session_id.is_empty() {
        return Err(invalid_input("sessionId must not be empty"));
    }
    if req.target_scopes.is_empty() {
        return Err(invalid_input("targetScopes must not be empty"));
    }

    let mut target_scopes = Vec::with_capacity(req.target_scopes.len());
    for raw in &req.target_scopes {
        let scope = Scope::parse_wire(raw).map_err(invalid_input)?;
        AccessController::check_service_ingest_scope(caller, &scope).map_err(map_access_error)?;
        target_scopes.push(scope);
    }

    // Resolve effective surface defensively: if an external caller targets `owner`, verify the
    // bound session surface so a group chat (or unbound session) can NEVER auto-activate owner rows.
    let binding = state
        .access
        .resolve_session_binding(&state.store, Some(&state.host), session_id, None)
        .await;
    let requested_surface = req.surface.as_deref().and_then(SurfaceKind::parse);
    let effective_surface = if caller == EXTENSION_ID {
        requested_surface.or(binding.surface)
    } else if binding.surface == Some(SurfaceKind::Group)
        || requested_surface == Some(SurfaceKind::Group)
    {
        Some(SurfaceKind::Group)
    } else if binding.surface == Some(SurfaceKind::Direct)
        && binding.counterpart.as_deref() == Some("owner")
    {
        Some(SurfaceKind::Direct)
    } else if target_scopes.iter().any(|s| s.kind == ScopeKind::Owner) {
        // Fail-closed: unbound or non-owner session targeting `owner` is treated as group/untrusted.
        Some(SurfaceKind::Group)
    } else {
        requested_surface.or(binding.surface)
    };

    let speakers: HashMap<String, SpeakerRole> = req
        .speakers
        .into_iter()
        .map(|(mid, speaker)| {
            let trimmed = speaker.trim();
            let role = if trimmed == "owner" {
                SpeakerRole::Owner
            } else {
                SpeakerRole::Other(trimmed.to_owned())
            };
            (mid, role)
        })
        .collect();

    let filter_message_ids = req.message_ids.map(|ids| {
        ids.into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect::<HashSet<_>>()
    });

    let cfg = state.config_snapshot();
    let warm = state.is_prefix_cache_warm(session_id, cfg.prefix_cache_ttl_secs);
    let job = ExtractionJob {
        session_id: session_id.to_owned(),
        target_scopes,
        seq_from: req.seq_from,
        seq_to: req.seq_to,
        filter_message_ids,
        prefix_cursor: None,
        speakers,
        custom_instructions: req.instructions,
        surface: effective_surface,
        caller_extension_id: caller.to_owned(),
        trigger: format!("service:{caller}"),
        prefix_cache_warm: warm,
    };

    if req.async_mode {
        state.enqueue_extraction(job);
        return Ok(json!({
            "queued": true,
        }));
    }

    let summary = state
        .execute_extraction(&job)
        .await
        .map_err(|e| HostError::new(WireErrorCode::InternalError, e))?;

    Ok(json!({
        "queued": false,
        "skippedEmpty": summary.skipped_empty,
        "opsApplied": summary.ops_applied,
        "opsDropped": summary.ops_dropped,
        "addedIds": summary.added_ids,
        "updatedIds": summary.updated_ids,
        "supersededIds": summary.superseded_ids,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RecordUpsertDto {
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

async fn handle_record_upsert(
    state: &crate::pipeline::MemoryState,
    caller: &str,
    input: Value,
) -> Result<Value, HostError> {
    let req: RecordUpsertDto = parse_dto(input)?;
    let scope = Scope::parse_wire(&req.scope).map_err(invalid_input)?;
    AccessController::check_service_direct_write(caller, &scope).map_err(map_access_error)?;

    let kind = RecordKind::parse(&req.kind)
        .ok_or_else(|| invalid_input(format!("invalid kind `{}`", req.kind)))?;

    let _lock = state
        .acquire_scope_locks(std::slice::from_ref(&scope))
        .await;
    let cfg = state.config_snapshot();
    let emb = state.active_embedding();
    let saved = save_single_record_with_fast_path(
        &state.store,
        emb.as_ref(),
        Some(&state.host),
        &cfg,
        scope,
        kind,
        req.topic,
        req.content,
        RecordOrigin::Explicit,
        req.sensitive,
        req.occurred_at,
        req.valid_until,
        Vec::new(),
        format!("service:{caller}"),
    )
    .await
    .map_err(|e| HostError::new(WireErrorCode::InvalidInput, e.to_string()))?;

    state.record_write_activity(1);

    Ok(json!({
        "id": saved.id,
        "scope": saved.scope.display_label(),
        "kind": saved.kind.as_str(),
        "status": saved.status.as_str(),
        "content": saved.content,
    }))
}

fn parse_dto<T: for<'de> Deserialize<'de>>(input: Value) -> Result<T, HostError> {
    serde_json::from_value(input).map_err(|e| invalid_input(format!("invalid service input: {e}")))
}

fn invalid_input(msg: impl Into<String>) -> HostError {
    HostError::new(WireErrorCode::InvalidInput, msg.into())
}

fn map_access_error(err: AccessError) -> HostError {
    match err {
        AccessError::Denied(msg) => HostError::new(WireErrorCode::PermissionDenied, msg),
        AccessError::InvalidInput(msg) => HostError::new(WireErrorCode::InvalidInput, msg),
        AccessError::Store(e) => HostError::new(WireErrorCode::InternalError, e.to_string()),
    }
}
