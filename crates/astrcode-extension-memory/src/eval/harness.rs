//! Feature-gated (`eval-harness`) programmatic harness exposing Memory v2's real store,
//! FTS5/IDF + potion int8 retrieval, and lifecycle mutations to `astrcode-eval` benchmarks.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use crate::{
    config::{EmbeddingConfig, EmbeddingMode, MemoryConfig},
    embedding::{EmbeddingHub, quantize_i8},
    model::{
        EvidenceRef, EvidenceRole, MemoryRecord, RecordKind, RecordOrigin, RecordStatus, Scope,
        ScopeKind, SurfaceKind, TimeRange, now_rfc3339,
    },
    pipeline::extract::{
        EXTRACTION_NEIGHBOR_LIMIT, TranscriptTurn, build_neighbor_query, build_valid_turn_map,
        format_transcript_for_llm, parse_extraction_json, profile_budget_for_scope,
        validate_raw_op,
    },
    policy::{
        EXTRACTOR_VERSION, L2FormatItem, build_extraction_prompt, combine_profile_text,
        format_l2_recalled_memory_with_context,
    },
    retrieval::{RecallRequest, recall},
    store::{
        StoreManager,
        reader::{get_profile, get_record, list_episodes},
        writer::{ApplyBatchRequest, BatchWriteOp, NewEpisodeInput, NewRecordInput, WriteCommand},
    },
};

const EMBED_BATCH_SIZE: usize = 4096;

#[derive(Debug, Clone)]
pub struct MemoryEvalConfig {
    pub embedding_mode: String,
    pub local_model_dir: Option<PathBuf>,
    pub cov_threshold: f32,
    pub idf_floor: f32,
    pub vec_threshold_override: Option<f32>,
    pub token_budget: Option<usize>,
    pub enable_timeline_ordering: bool,
    pub enable_episodes: bool,
}

impl Default for MemoryEvalConfig {
    fn default() -> Self {
        let def = MemoryConfig::default();
        Self {
            embedding_mode: "none".to_owned(),
            local_model_dir: None,
            cov_threshold: def.cov_threshold,
            idf_floor: def.idf_floor,
            vec_threshold_override: def.vec_threshold_override,
            token_budget: None,
            enable_timeline_ordering: def.enable_timeline_ordering,
            enable_episodes: def.enable_episodes,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EvalRecordSpec {
    pub id: Option<String>,
    pub scope: String,
    pub kind: String,
    pub topic: Option<String>,
    pub content: String,
    pub status: String,
    pub sensitive: bool,
    pub occurred_at: Option<String>,
    pub valid_from: Option<String>,
    pub valid_until: Option<String>,
    pub evidence_session_id: Option<String>,
    pub evidence_message_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct EvalRecallHit {
    pub id: String,
    pub scope: String,
    pub content: String,
    pub score: f32,
    pub status: String,
    pub evidence: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct EvalTranscriptTurn {
    pub seq: u64,
    pub message_id: String,
    pub role: String,
    pub text: String,
    pub timestamp: String,
    pub speaker_is_owner: bool,
    pub speaker_label: String,
}

/// Opaque snapshot returned by [`MemoryEvalEngine::prepare_extraction`] and consumed by
/// [`MemoryEvalEngine::apply_extraction_response`] so E2E benchmarks run the exact production
/// reconciliation and trust-gate validation logic.
pub struct EvalPreparedExtraction {
    pub static_instructions: String,
    pub dynamic_input: String,
    session_id: String,
    target_scopes: Vec<Scope>,
    turns: Vec<TranscriptTurn>,
    neighbor_map: HashMap<String, MemoryRecord>,
}

#[derive(Debug, Clone, Default)]
pub struct EvalExtractionApplySummary {
    pub ops_applied: usize,
    pub ops_dropped: usize,
    pub added_ids: Vec<String>,
    pub updated_ids: Vec<String>,
    pub superseded_ids: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct EvalRecallResult {
    pub hits: Vec<EvalRecallHit>,
    pub total_chars: usize,
    pub skipped_stopword_only: bool,
    pub fts_degraded: bool,
    pub vec_degraded: bool,
}

/// Reusable embedding backend handle so multi-instance benchmarks load local
/// models (e.g. `potion-multilingual-128M`) once per process instead of per instance.
#[derive(Clone)]
pub struct SharedEvalEmbedder {
    backend: Option<Arc<dyn crate::embedding::EmbeddingBackend>>,
}

impl SharedEvalEmbedder {
    pub fn load(data_root: &std::path::Path, eval_cfg: &MemoryEvalConfig) -> Result<Self, String> {
        let config = build_memory_config(eval_cfg)?;
        let hub = EmbeddingHub::new(data_root, &config.embedding);
        let backend = hub.active_backend();
        if backend.is_none()
            && matches!(
                config.embedding.mode,
                EmbeddingMode::Local | EmbeddingMode::Api
            )
        {
            let detail = hub
                .status()
                .last_error
                .unwrap_or_else(|| "backend unavailable".to_owned());
            return Err(format!(
                "requested embedding mode {:?} could not initialize: {detail}",
                config.embedding.mode
            ));
        }
        Ok(Self { backend })
    }

    pub fn none() -> Self {
        Self { backend: None }
    }

    pub fn active_model_id(&self) -> Option<String> {
        self.backend.as_ref().map(|b| b.model_id().to_owned())
    }
}

fn build_memory_config(eval_cfg: &MemoryEvalConfig) -> Result<MemoryConfig, String> {
    let mode = match eval_cfg.embedding_mode.trim().to_ascii_lowercase().as_str() {
        "none" => EmbeddingMode::None,
        "local" => EmbeddingMode::Local,
        "api" => EmbeddingMode::Api,
        _ => EmbeddingMode::Auto,
    };
    let config = MemoryConfig {
        cov_threshold: eval_cfg.cov_threshold,
        idf_floor: eval_cfg.idf_floor,
        vec_threshold_override: eval_cfg.vec_threshold_override,
        enable_timeline_ordering: eval_cfg.enable_timeline_ordering,
        enable_episodes: eval_cfg.enable_episodes,
        embedding: EmbeddingConfig {
            mode,
            local_model_dir: eval_cfg
                .local_model_dir
                .clone()
                .map(|p| p.to_string_lossy().into_owned()),
            ..EmbeddingConfig::default()
        },
        ..MemoryConfig::default()
    };
    config.validate().map_err(|e| e.to_string())?;
    Ok(config)
}

pub struct MemoryEvalEngine {
    store: StoreManager,
    embedding: Option<Arc<dyn crate::embedding::EmbeddingBackend>>,
    config: MemoryConfig,
}

impl MemoryEvalEngine {
    pub fn open(data_root: PathBuf, eval_cfg: MemoryEvalConfig) -> Result<Self, String> {
        let embedder = SharedEvalEmbedder::load(&data_root, &eval_cfg)?;
        Self::open_with_embedder(data_root, eval_cfg, embedder)
    }

    pub fn open_with_embedder(
        data_root: PathBuf,
        eval_cfg: MemoryEvalConfig,
        embedder: SharedEvalEmbedder,
    ) -> Result<Self, String> {
        let config = build_memory_config(&eval_cfg)?;
        let store = StoreManager::open(data_root).map_err(|e| e.to_string())?;
        Ok(Self {
            store,
            embedding: embedder.backend,
            config,
        })
    }

    pub fn active_embedding_model(&self) -> Option<String> {
        self.embedding.as_ref().map(|b| b.model_id().to_owned())
    }

    /// Batch-ingests records per scope and eagerly embeds active records when an embedding backend
    /// is active so benchmark retrieval runs at steady state.
    pub async fn ingest_records(
        &self,
        records: Vec<EvalRecordSpec>,
    ) -> Result<Vec<String>, String> {
        let now = now_rfc3339();
        let mut by_scope: HashMap<Scope, Vec<(NewRecordInput, bool)>> = HashMap::new();
        for rec in records {
            let scope = Scope::parse_wire(&rec.scope)?;
            let kind = RecordKind::parse(&rec.kind).unwrap_or(RecordKind::Fact);
            let status = RecordStatus::parse(&rec.status).unwrap_or(RecordStatus::Active);
            let is_active = status == RecordStatus::Active;
            let evidence = match (rec.evidence_session_id, rec.evidence_message_id) {
                (Some(sid), Some(mid)) => vec![EvidenceRef {
                    session_id: sid,
                    message_id: mid,
                    role: EvidenceRole::User,
                    event_seq: None,
                }],
                _ => Vec::new(),
            };
            let occurred_at = if kind == RecordKind::Event {
                Some(
                    rec.occurred_at
                        .or_else(|| rec.valid_from.clone())
                        .unwrap_or_else(|| now.clone()),
                )
            } else {
                rec.occurred_at
            };
            let input = NewRecordInput {
                id: rec.id,
                kind,
                topic: rec.topic,
                content: rec.content,
                origin: RecordOrigin::Explicit,
                status,
                sensitive: rec.sensitive,
                occurred_at,
                valid_from: rec.valid_from.unwrap_or_else(|| now.clone()),
                valid_until: rec.valid_until,
                evidence,
                code_refs: Vec::new(),
                audit_reason: None,
            };
            by_scope.entry(scope).or_default().push((input, is_active));
        }

        let mut all_ids = Vec::new();
        let backend = self.embedding.clone();

        for (scope, items) in by_scope {
            let Some(handle) = self
                .store
                .handle_for_scope(&scope, true)
                .await
                .map_err(|e| e.to_string())?
            else {
                continue;
            };
            let budget = profile_budget_for_scope(&self.config, &scope);

            let mut to_embed: Vec<(String, String)> = Vec::new();
            let mut ops = Vec::with_capacity(items.len());
            for (input, is_active) in items {
                let text_for_embed = match input.topic.as_deref() {
                    Some(t) if !t.trim().is_empty() => format!("{t}: {}", input.content),
                    _ => input.content.clone(),
                };
                ops.push((BatchWriteOp::Add(input), is_active, text_for_embed));
            }

            // Write in chunks of 4096 so large benchmark corpora (e.g. 150k recall-eval chunks)
            // don't incur hundreds of redundant SQLite WAL syncs and deterministic profile rebuilds.
            for chunk in ops.chunks(4096) {
                let batch_ops: Vec<BatchWriteOp> =
                    chunk.iter().map(|(op, _, _)| op.clone()).collect();
                let outcome = handle
                    .writer()
                    .send_and_wait(|reply| WriteCommand::ApplyBatch {
                        req: ApplyBatchRequest {
                            scope: scope.clone(),
                            expected_write_seq: None,
                            expected_revisions: Vec::new(),
                            ops: batch_ops,
                            actor: "eval".into(),
                            extractor_version: None,
                            reason: Some("eval_ingest".into()),
                            cursor_advance: None,
                            profile_budget: budget,
                        },
                        reply,
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                for (id, (_, is_active, embed_text)) in outcome.added_ids.iter().zip(chunk.iter()) {
                    all_ids.push(id.clone());
                    if *is_active && backend.is_some() {
                        to_embed.push((id.clone(), embed_text.clone()));
                    }
                }
            }

            if let Some(ref emb) = backend
                && !to_embed.is_empty()
            {
                let model_id = emb.model_id().to_owned();
                for chunk in to_embed.chunks(EMBED_BATCH_SIZE) {
                    let texts: Vec<String> = chunk.iter().map(|(_, t)| t.clone()).collect();
                    let vecs = emb
                        .embed_passages(&texts)
                        .await
                        .map_err(|e| e.to_string())?;
                    let mut entries = Vec::with_capacity(vecs.len());
                    for ((id, _), vec_f32) in chunk.iter().zip(vecs) {
                        if vec_f32.is_empty() {
                            continue;
                        }
                        let dim = vec_f32.len();
                        let (scale, bytes) = quantize_i8(&vec_f32);
                        entries.push((id.clone(), dim, scale, bytes));
                    }
                    if !entries.is_empty() {
                        let mid = model_id.clone();
                        handle
                            .writer()
                            .send_and_wait(|reply| WriteCommand::UpsertVectors {
                                model_id: mid,
                                entries,
                                reply,
                            })
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                }
            }
        }

        Ok(all_ids)
    }

    pub async fn supersede_record(
        &self,
        scope_wire: &str,
        old_id: &str,
        replacement: EvalRecordSpec,
    ) -> Result<String, String> {
        let scope = Scope::parse_wire(scope_wire)?;
        let Some(handle) = self
            .store
            .handle_for_scope(&scope, true)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Err(format!("missing handle for {scope_wire}"));
        };
        let now = now_rfc3339();
        let kind = RecordKind::parse(&replacement.kind).unwrap_or(RecordKind::Fact);
        let budget = profile_budget_for_scope(&self.config, &scope);
        let text_for_embed = replacement.content.clone();
        let outcome = handle
            .writer()
            .send_and_wait(|reply| WriteCommand::ApplyBatch {
                req: ApplyBatchRequest {
                    scope: scope.clone(),
                    expected_write_seq: None,
                    expected_revisions: Vec::new(),
                    ops: vec![BatchWriteOp::Supersede {
                        old_ids: vec![old_id.to_owned()],
                        replacement: NewRecordInput {
                            id: replacement.id,
                            kind,
                            topic: replacement.topic,
                            content: replacement.content,
                            origin: RecordOrigin::Explicit,
                            status: RecordStatus::Active,
                            sensitive: replacement.sensitive,
                            occurred_at: replacement.occurred_at,
                            valid_from: replacement.valid_from.unwrap_or(now),
                            valid_until: replacement.valid_until,
                            evidence: Vec::new(),
                            code_refs: Vec::new(),
                            audit_reason: None,
                        },
                    }],
                    actor: "eval".into(),
                    extractor_version: None,
                    reason: Some("eval_supersede".into()),
                    cursor_advance: None,
                    profile_budget: budget,
                },
                reply,
            })
            .await
            .map_err(|e| e.to_string())?;

        let new_id = outcome
            .superseded_pairs
            .first()
            .map(|(_, n)| n.clone())
            .ok_or_else(|| "supersede produced no replacement".to_owned())?;

        if let Some(ref emb) = self.embedding
            && let Ok(vecs) = emb.embed_passages(&[text_for_embed]).await
            && let Some(vec_f32) = vecs.into_iter().next()
            && !vec_f32.is_empty()
        {
            let dim = vec_f32.len();
            let (scale, bytes) = quantize_i8(&vec_f32);
            let mid = emb.model_id().to_owned();
            let _ = handle
                .writer()
                .send_and_wait(|reply| WriteCommand::UpsertVectors {
                    model_id: mid,
                    entries: vec![(new_id.clone(), dim, scale, bytes)],
                    reply,
                })
                .await;
        }
        Ok(new_id)
    }

    pub async fn archive_record(&self, scope_wire: &str, id: &str) -> Result<(), String> {
        let scope = Scope::parse_wire(scope_wire)?;
        let Some(handle) = self
            .store
            .handle_for_scope(&scope, false)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(());
        };
        let budget = profile_budget_for_scope(&self.config, &scope);
        handle
            .writer()
            .send_and_wait(|reply| WriteCommand::Archive {
                scope,
                ids: vec![id.to_owned()],
                match_pattern: None,
                actor: "eval".into(),
                reason: Some("eval_archive".into()),
                profile_budget: budget,
                reply,
            })
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn forget_record(&self, scope_wire: &str, id: &str) -> Result<(), String> {
        let scope = Scope::parse_wire(scope_wire)?;
        let Some(handle) = self
            .store
            .handle_for_scope(&scope, false)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(());
        };
        let budget = profile_budget_for_scope(&self.config, &scope);
        self.store
            .forget_record(&handle, id, "eval", budget)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn recall(
        &self,
        scope_wires: &[String],
        query: &str,
        max_items: usize,
        apply_gate: bool,
        include_history: bool,
        time_from: Option<String>,
        time_to: Option<String>,
    ) -> Result<EvalRecallResult, String> {
        let mut scopes = Vec::with_capacity(scope_wires.len());
        for s in scope_wires {
            scopes.push(Scope::parse_wire(s)?);
        }
        let outcome = recall(
            &self.store,
            self.embedding.as_ref(),
            &self.config,
            &RecallRequest {
                scopes,
                query: query.to_owned(),
                time_range: TimeRange {
                    from: time_from,
                    to: time_to,
                },
                topic_filter: None,
                kind_filter: None,
                include_history,
                token_budget: None,
                max_items,
                exclude_record_ids: HashSet::new(),
                apply_gate,
                skip_if_empty_tokens: false,
            },
        )
        .await
        .map_err(|e| e.to_string())?;

        let mut total_chars = 0usize;
        let mut hits = Vec::with_capacity(outcome.hits.len());
        for hit in outcome.hits {
            total_chars += hit.record.content.chars().count();
            let evidence = hit
                .record
                .evidence
                .into_iter()
                .map(|e| (e.session_id, e.message_id))
                .collect();
            hits.push(EvalRecallHit {
                id: hit.record.id,
                scope: hit.record.scope.display_label(),
                content: hit.record.content,
                score: hit.score,
                status: hit.record.status.as_str().to_owned(),
                evidence,
            });
        }

        Ok(EvalRecallResult {
            hits,
            total_chars,
            skipped_stopword_only: outcome.skipped_stopword_only,
            fts_degraded: outcome.fts_degraded,
            vec_degraded: outcome.vec_degraded,
        })
    }

    /// Runs production recall and formats the returned hits with Memory v2's exact
    /// `<recalled-memory>` refusal-boundary prompt block (§7).
    #[allow(clippy::too_many_arguments)]
    pub async fn recall_formatted_l2(
        &self,
        scope_wires: &[String],
        query: &str,
        max_items: usize,
        apply_gate: bool,
        include_history: bool,
        time_from: Option<String>,
        time_to: Option<String>,
    ) -> Result<(Option<String>, EvalRecallResult), String> {
        let mut scopes = Vec::with_capacity(scope_wires.len());
        for s in scope_wires {
            scopes.push(Scope::parse_wire(s)?);
        }
        let outcome = recall(
            &self.store,
            self.embedding.as_ref(),
            &self.config,
            &RecallRequest {
                scopes,
                query: query.to_owned(),
                time_range: TimeRange {
                    from: time_from,
                    to: time_to,
                },
                topic_filter: None,
                kind_filter: None,
                include_history,
                token_budget: None,
                max_items,
                exclude_record_ids: HashSet::new(),
                apply_gate,
                skip_if_empty_tokens: false,
            },
        )
        .await
        .map_err(|e| e.to_string())?;

        let format_items: Vec<L2FormatItem> = outcome
            .hits
            .iter()
            .map(|h| L2FormatItem {
                record: h.record.clone(),
                recently_superseded_predecessor: h.recently_superseded_predecessor,
            })
            .collect();
        let formatted = format_l2_recalled_memory_with_context(
            &format_items,
            &outcome.expanded_episodes,
            self.config.enable_timeline_ordering,
        );

        let mut total_chars = 0usize;
        let mut hits = Vec::with_capacity(outcome.hits.len());
        for hit in outcome.hits {
            total_chars += hit.record.content.chars().count();
            let evidence = hit
                .record
                .evidence
                .into_iter()
                .map(|e| (e.session_id, e.message_id))
                .collect();
            hits.push(EvalRecallHit {
                id: hit.record.id,
                scope: hit.record.scope.display_label(),
                content: hit.record.content,
                score: hit.score,
                status: hit.record.status.as_str().to_owned(),
                evidence,
            });
        }
        Ok((
            formatted,
            EvalRecallResult {
                hits,
                total_chars,
                skipped_stopword_only: outcome.skipped_stopword_only,
                fts_degraded: outcome.fts_degraded,
                vec_degraded: outcome.vec_degraded,
            },
        ))
    }

    /// Reads the rendered deterministic L1 profile text for `scope_wire`, if non-empty.
    pub async fn get_profile_text(&self, scope_wire: &str) -> Result<Option<String>, String> {
        let scope = Scope::parse_wire(scope_wire)?;
        let Some(handle) = self
            .store
            .handle_for_scope(&scope, false)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        let prof = self
            .store
            .read(&handle, move |conn| get_profile(conn, &scope))
            .await
            .map_err(|e| e.to_string())?;
        Ok(combine_profile_text(prof.as_ref()))
    }

    /// Builds Memory v2's exact production single-call extraction + reconciliation prompt (§8.4)
    /// against current stored profiles and top-20 retrieved neighbor records.
    pub async fn prepare_extraction(
        &self,
        session_id: &str,
        scope_wires: &[String],
        turns: &[EvalTranscriptTurn],
        custom_instructions: Option<&str>,
        now: &str,
    ) -> Result<EvalPreparedExtraction, String> {
        let mut target_scopes = Vec::with_capacity(scope_wires.len());
        for s in scope_wires {
            target_scopes.push(Scope::parse_wire(s)?);
        }
        target_scopes.sort();
        target_scopes.dedup();

        let mut profile_summaries = Vec::new();
        for scope in &target_scopes {
            if let Some(handle) = self
                .store
                .handle_for_scope(scope, false)
                .await
                .map_err(|e| e.to_string())?
            {
                let sc = scope.clone();
                let prof = self
                    .store
                    .read(&handle, move |conn| get_profile(conn, &sc))
                    .await
                    .map_err(|e| e.to_string())?;
                if let Some(text) = combine_profile_text(prof.as_ref()) {
                    profile_summaries.push((scope.clone(), text));
                }
            }
        }

        let internal_turns: Vec<TranscriptTurn> = turns
            .iter()
            .map(|t| TranscriptTurn {
                seq: t.seq,
                message_id: t.message_id.clone(),
                role: EvidenceRole::parse(&t.role).unwrap_or(EvidenceRole::User),
                text: t.text.clone(),
                timestamp: t.timestamp.clone(),
                speaker_is_owner: t.speaker_is_owner,
                speaker_label: t.speaker_label.clone(),
            })
            .collect();

        let neighbor_query = build_neighbor_query(&internal_turns);
        let neighbor_outcome = recall(
            &self.store,
            self.embedding.as_ref(),
            &self.config,
            &RecallRequest {
                scopes: target_scopes.clone(),
                query: neighbor_query.clone(),
                time_range: TimeRange::default(),
                topic_filter: None,
                kind_filter: None,
                include_history: false,
                token_budget: None,
                max_items: EXTRACTION_NEIGHBOR_LIMIT,
                exclude_record_ids: HashSet::new(),
                apply_gate: false,
                skip_if_empty_tokens: false,
            },
        )
        .await
        .map_err(|e| e.to_string())?;

        let neighbors: Vec<MemoryRecord> = neighbor_outcome
            .hits
            .into_iter()
            .map(|h| h.record)
            .collect();
        let neighbor_map: HashMap<String, MemoryRecord> = neighbors
            .iter()
            .cloned()
            .map(|r| (r.id.clone(), r))
            .collect();

        let (transcript_block, _, _) = format_transcript_for_llm(&internal_turns);
        let prompt_parts = build_extraction_prompt(
            &target_scopes,
            &profile_summaries,
            &neighbors,
            None,
            &transcript_block,
            self.config.extraction_guidance.as_deref(),
            custom_instructions,
            now,
        );

        Ok(EvalPreparedExtraction {
            static_instructions: prompt_parts.static_instructions,
            dynamic_input: prompt_parts.dynamic_input,
            session_id: session_id.to_owned(),
            target_scopes,
            turns: internal_turns,
            neighbor_map,
        })
    }

    /// Parses an extraction LLM response, enforces Memory v2's exact structural validation & trust
    /// gate (`validate_raw_op`), commits atomically per scope, and eagerly embeds active records.
    pub async fn apply_extraction_response(
        &self,
        prepared: &EvalPreparedExtraction,
        raw_llm_output: &str,
        surface: Option<&str>,
        now: &str,
    ) -> Result<EvalExtractionApplySummary, String> {
        let parsed = parse_extraction_json(raw_llm_output)?;
        let valid_turn_map = build_valid_turn_map(&prepared.turns);
        let allowed_set: HashSet<Scope> = prepared.target_scopes.iter().cloned().collect();
        let default_scope =
            (prepared.target_scopes.len() == 1).then(|| prepared.target_scopes[0].clone());
        let surface_kind = surface.and_then(SurfaceKind::parse);

        let mut ops_by_scope: HashMap<Scope, Vec<BatchWriteOp>> = HashMap::new();
        let mut seen_mutated_ids: HashSet<String> = HashSet::new();
        let mut summary = EvalExtractionApplySummary::default();

        for raw in parsed.ops {
            let Some((scope, batch_ops, referenced_revs)) = validate_raw_op(
                raw,
                &allowed_set,
                default_scope.as_ref(),
                &prepared.neighbor_map,
                &valid_turn_map,
                &prepared.session_id,
                surface_kind,
                now,
            ) else {
                summary.ops_dropped += 1;
                continue;
            };
            if !batch_ops.is_empty() {
                if referenced_revs
                    .iter()
                    .any(|(tid, _)| seen_mutated_ids.contains(tid))
                {
                    summary.ops_dropped += 1;
                    continue;
                }
                for (tid, _) in referenced_revs {
                    seen_mutated_ids.insert(tid);
                }
                ops_by_scope.entry(scope).or_default().extend(batch_ops);
            }
        }

        let backend = self.embedding.clone();
        let mut committed_ids_by_scope: HashMap<Scope, Vec<String>> = HashMap::new();
        for scope in &prepared.target_scopes {
            let Some(scope_ops) = ops_by_scope.remove(scope) else {
                continue;
            };
            if scope_ops.is_empty() {
                continue;
            }
            let Some(handle) = self
                .store
                .handle_for_scope(scope, true)
                .await
                .map_err(|e| e.to_string())?
            else {
                continue;
            };
            let budget = profile_budget_for_scope(&self.config, scope);
            let outcome = handle
                .writer()
                .send_and_wait(|reply| WriteCommand::ApplyBatch {
                    req: ApplyBatchRequest {
                        scope: scope.clone(),
                        expected_write_seq: None,
                        expected_revisions: Vec::new(),
                        ops: scope_ops,
                        actor: "extraction".into(),
                        extractor_version: Some(EXTRACTOR_VERSION.to_owned()),
                        reason: Some("eval_e2e_extract".into()),
                        cursor_advance: None,
                        profile_budget: budget,
                    },
                    reply,
                })
                .await
                .map_err(|e| e.to_string())?;

            let mut distinct_sup_new: Vec<String> = Vec::new();
            for (_, new_id) in &outcome.superseded_pairs {
                if !distinct_sup_new.contains(new_id) {
                    distinct_sup_new.push(new_id.clone());
                }
            }
            let mut touched_ids = Vec::new();
            touched_ids.extend(outcome.added_ids.iter().cloned());
            touched_ids.extend(outcome.updated_ids.iter().cloned());
            touched_ids.extend(distinct_sup_new.iter().cloned());
            committed_ids_by_scope
                .entry(scope.clone())
                .or_default()
                .extend(touched_ids.iter().cloned());

            summary.ops_applied += outcome.added_ids.len()
                + outcome.updated_ids.len()
                + distinct_sup_new.len()
                + outcome.archived_ids.len();
            summary.added_ids.extend(outcome.added_ids);
            summary.updated_ids.extend(outcome.updated_ids);
            summary.superseded_ids.extend(distinct_sup_new);

            if let Some(ref emb) = backend
                && !touched_ids.is_empty()
            {
                let mut to_embed = Vec::new();
                for id in touched_ids {
                    let id_c = id.clone();
                    if let Ok(Some(rec)) = self
                        .store
                        .read(&handle, move |conn| get_record(conn, &id_c))
                        .await
                        && rec.status == RecordStatus::Active
                    {
                        let text = match rec.topic.as_deref() {
                            Some(t) if !t.trim().is_empty() => format!("{t}: {}", rec.content),
                            _ => rec.content,
                        };
                        to_embed.push((rec.id, text));
                    }
                }
                if !to_embed.is_empty() {
                    let texts: Vec<String> = to_embed.iter().map(|(_, t)| t.clone()).collect();
                    if let Ok(vecs) = emb.embed_passages(&texts).await {
                        let mut entries = Vec::with_capacity(vecs.len());
                        for ((id, _), v) in to_embed.into_iter().zip(vecs) {
                            if !v.is_empty() {
                                let dim = v.len();
                                let (scale, bytes) = quantize_i8(&v);
                                entries.push((id, dim, scale, bytes));
                            }
                        }
                        if !entries.is_empty() {
                            let mid = emb.model_id().to_owned();
                            let _ = handle
                                .writer()
                                .send_and_wait(|reply| WriteCommand::UpsertVectors {
                                    model_id: mid,
                                    entries,
                                    reply,
                                })
                                .await;
                        }
                    }
                }
            }
        }

        // Persist multi-segment episode when `enable_episodes` is active and `sessionDigest` was returned.
        if self.config.enable_episodes
            && let Some(digest_raw) = parsed.session_digest
            && let (Some(title), Some(summary_text)) = (
                digest_raw
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                digest_raw
                    .summary
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
            )
            && let Some(ep_scope) = prepared
                .target_scopes
                .iter()
                .rev()
                .find(|s| s.kind != ScopeKind::Owner)
                .or_else(|| prepared.target_scopes.first())
            && let Ok(Some(handle)) = self.store.handle_for_scope(ep_scope, true).await
        {
            let seq_from = prepared.turns.first().map(|t| t.seq).unwrap_or(0);
            let seq_to = prepared.turns.last().map(|t| t.seq).unwrap_or(seq_from);
            let started_at = prepared
                .turns
                .first()
                .map(|t| t.timestamp.clone())
                .unwrap_or_else(|| now.to_owned());
            let ended_at = prepared
                .turns
                .last()
                .map(|t| t.timestamp.clone())
                .unwrap_or_else(|| now.to_owned());
            let record_ids = committed_ids_by_scope
                .get(ep_scope)
                .cloned()
                .unwrap_or_default();
            let episode = NewEpisodeInput {
                scope: ep_scope.clone(),
                session_id: prepared.session_id.clone(),
                trigger: "ingest".to_owned(),
                seq_from,
                seq_to,
                started_at,
                ended_at,
                title: title.to_owned(),
                summary: summary_text.to_owned(),
                record_ids,
            };
            let _ = handle
                .writer()
                .send_and_wait(|reply| WriteCommand::AppendEpisode { episode, reply })
                .await;
        }

        Ok(summary)
    }

    /// Seeds linked episodes for existing active records so governance benchmarks (`TimlMemBench`)
    /// verify zero-residual `forget` across `episodes` and `episode_records`.
    pub async fn seed_episodes_for_records(
        &self,
        scope_wire: &str,
        items: &[(String, String, String, String)], // (record_id, session_id, topic, content)
    ) -> Result<(), String> {
        if !self.config.enable_episodes {
            return Ok(());
        }
        let scope = Scope::parse_wire(scope_wire)?;
        let Some(handle) = self
            .store
            .handle_for_scope(&scope, true)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(());
        };
        let now = now_rfc3339();
        for (idx, (rid, sid, topic, content)) in items.iter().enumerate() {
            let episode = NewEpisodeInput {
                scope: scope.clone(),
                session_id: sid.clone(),
                trigger: "ingest".to_owned(),
                seq_from: (idx + 1) as u64,
                seq_to: (idx + 1) as u64,
                started_at: now.clone(),
                ended_at: now.clone(),
                title: topic.clone(),
                summary: content.chars().take(120).collect(),
                record_ids: vec![rid.clone()],
            };
            handle
                .writer()
                .send_and_wait(|reply| WriteCommand::AppendEpisode { episode, reply })
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Counts any episode still referencing a physically forgotten record ID. Must be `0`.
    pub async fn count_leaked_episode_refs(
        &self,
        scope_wire: &str,
        forgotten_ids: &HashSet<String>,
    ) -> Result<usize, String> {
        let scope = Scope::parse_wire(scope_wire)?;
        let Some(handle) = self
            .store
            .handle_for_scope(&scope, false)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(0);
        };
        let sc = scope.clone();
        let episodes = self
            .store
            .read(&handle, move |conn| {
                list_episodes(conn, &sc, None, 10_000, true)
            })
            .await
            .map_err(|e| e.to_string())?;

        Ok(episodes
            .iter()
            .filter(|ep| ep.record_ids.iter().any(|rid| forgotten_ids.contains(rid)))
            .count())
    }

    pub async fn shutdown(&self) {
        self.store.shutdown().await;
    }
}
