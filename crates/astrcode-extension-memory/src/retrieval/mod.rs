//! Hybrid retrieval engine: two-column BM25 (FTS5) + lazy int8 vector cosine + absolute gating
//! (per-model cosine threshold OR smoothed IDF-weighted coverage with IDF floor) + RRF ranking (§6).

pub(crate) mod tokenizer;
pub(crate) mod vector_cache;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use crate::{
    config::MemoryConfig,
    embedding::{EmbeddingBackend, default_vec_threshold},
    model::{MemoryRecord, RecordStatus, Scope, TimeRange, is_expired, now_rfc3339},
    policy::estimate_tokens,
    retrieval::tokenizer::{QueryColumn, QueryTokens, candidate_token_set, tokenize_query},
    store::{
        DbHandle, StoreManager,
        reader::{
            StoreResult, fts_doc_count, fts_term_doc_freqs, get_records_by_ids, list_records,
            load_all_vectors_for_model, load_supersede_history, search_fts_top_k,
        },
    },
};

const CANDIDATE_TOP_K: usize = 30;
const RRF_K: f32 = 60.0;
const SMALL_CORPUS_N_THRESHOLD: usize = 10;

#[derive(Debug, Clone)]
pub(crate) struct RecallRequest {
    /// Already ACL-authorized scopes.
    pub scopes: Vec<Scope>,
    pub query: String,
    pub time_range: TimeRange,
    pub include_history: bool,
    pub token_budget: Option<usize>,
    pub max_items: usize,
    pub exclude_record_ids: HashSet<String>,
    /// True for L2 recall, `memory_search`, and `memory.recall@2`. False for extraction neighbor lookup.
    pub apply_gate: bool,
    /// When true (L2 auto-recall), stopword-only queries skip immediately without embedding.
    pub skip_if_empty_tokens: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct RecallCandidateDebug {
    pub record_id: String,
    pub scope: String,
    pub content_preview: String,
    pub bm25_rank: Option<usize>,
    pub bm25_score: Option<f64>,
    pub vec_rank: Option<usize>,
    pub vec_cosine: Option<f32>,
    pub lexical_coverage: f32,
    pub max_matched_idf: f32,
    pub passed_vec_gate: bool,
    pub passed_lex_gate: bool,
    pub rrf_score: f32,
    pub selected: bool,
    pub drop_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct RecallHit {
    pub record: MemoryRecord,
    pub score: f32,
    pub history: Vec<MemoryRecord>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RecallOutcome {
    pub hits: Vec<RecallHit>,
    pub skipped_stopword_only: bool,
    pub fts_degraded: bool,
    pub vec_degraded: bool,
    pub debug: Vec<RecallCandidateDebug>,
}

struct DbCandidate {
    record: MemoryRecord,
    handle: Arc<DbHandle>,
    bm25_rank: Option<usize>,
    bm25_score: Option<f64>,
    vec_cosine: Option<f32>,
    lexical_coverage: f32,
    max_matched_idf: f32,
    passed_vec_gate: bool,
    passed_lex_gate: bool,
}

/// Computes smoothed positive BM25 IDF (§6.3):
/// `ln(1 + (N - df + 0.5) / (df + 0.5))`, clamping OOV `df == 0` to `1` so out-of-vocabulary
/// filler terms in natural-language queries do not outweigh exact unique (`df = 1`) matches by 3x.
pub(crate) fn smoothed_idf(corpus_n: usize, df: usize) -> f32 {
    let eff_df = df.max(1);
    let n = corpus_n.max(eff_df) as f64;
    let d = eff_df as f64;
    (1.0 + (n - d + 0.5) / (d + 0.5)).ln() as f32
}

/// Computes IDF-weighted lexical coverage and the highest matched term IDF for one candidate (§6.3).
pub(crate) fn compute_lexical_coverage(
    query: &QueryTokens,
    candidate_content: &str,
    candidate_topic: Option<&str>,
    corpus_n: usize,
    term_dfs: &HashMap<String, usize>,
) -> (f32, f32) {
    if query.tokens.is_empty() {
        return (0.0, 0.0);
    }
    let doc_tokens = candidate_token_set(candidate_content, candidate_topic, query.column);
    let mut denom = 0.0_f32;
    let mut numer = 0.0_f32;
    let mut max_matched_idf = 0.0_f32;

    for token in &query.tokens {
        let df = term_dfs.get(token).copied().unwrap_or(0);
        let idf = smoothed_idf(corpus_n, df);
        denom += idf;
        if doc_tokens.contains(token) {
            numer += idf;
            if idf > max_matched_idf {
                max_matched_idf = idf;
            }
        }
    }
    if denom <= f32::EPSILON {
        (0.0, 0.0)
    } else {
        (numer / denom, max_matched_idf)
    }
}

pub(crate) async fn recall(
    store: &StoreManager,
    embedding: Option<&Arc<dyn EmbeddingBackend>>,
    config: &MemoryConfig,
    req: &RecallRequest,
) -> StoreResult<RecallOutcome> {
    if req.scopes.is_empty() || req.max_items == 0 {
        return Ok(RecallOutcome::default());
    }

    let query_tokens = tokenize_query(&req.query);
    if query_tokens.is_empty() && req.skip_if_empty_tokens && req.time_range.is_empty() {
        return Ok(RecallOutcome {
            skipped_stopword_only: true,
            ..RecallOutcome::default()
        });
    }

    // Partition scopes into global DB vs per-project DBs.
    let mut global_scopes = Vec::new();
    let mut project_scopes: HashMap<String, Vec<Scope>> = HashMap::new();
    for scope in &req.scopes {
        if scope.kind.lives_in_project_db() {
            project_scopes
                .entry(scope.id.clone())
                .or_default()
                .push(scope.clone());
        } else {
            global_scopes.push(scope.clone());
        }
    }

    let mut targets: Vec<(Arc<DbHandle>, Vec<Scope>)> = Vec::new();
    if !global_scopes.is_empty() {
        targets.push((Arc::clone(store.global()), global_scopes));
    }
    for (project_key, scopes) in project_scopes {
        if let Some(handle) = store.open_project_if_exists(&project_key).await? {
            targets.push((handle, scopes));
        }
    }
    if targets.is_empty() {
        return Ok(RecallOutcome::default());
    }

    // Embed query once across all target DBs (skip if query is blank, e.g. pure time-range filter).
    let mut vec_degraded = embedding.is_none();
    let query_vec: Option<(String, Vec<f32>)> = if let Some(backend) = embedding
        && !req.query.trim().is_empty()
    {
        match backend.embed_query(&req.query).await {
            Ok(vec) if !vec.is_empty() => Some((backend.model_id().to_owned(), vec)),
            Ok(_) => {
                vec_degraded = true;
                None
            },
            Err(error) => {
                tracing::debug!(%error, "query embedding failed; degrading recall to BM25");
                vec_degraded = true;
                None
            },
        }
    } else {
        None
    };

    let now = now_rfc3339();
    let mut fts_degraded = false;
    let mut all_candidates: Vec<DbCandidate> = Vec::new();

    for (handle, db_scopes) in targets {
        let db_fts_rebuilding = handle.writer().is_fts_rebuilding();
        if db_fts_rebuilding {
            fts_degraded = true;
        }

        // 1. Lazy-load per-DB vector cache if an embedding vector is available.
        let vec_hits: Vec<(String, f32)> = if let Some((ref model_id, ref q_vec)) = query_vec {
            ensure_vector_cache_loaded(store, &handle, model_id).await?;
            handle.writer().vector_cache().top_k(
                model_id,
                q_vec,
                &db_scopes,
                req.include_history,
                CANDIDATE_TOP_K,
            )
        } else {
            Vec::new()
        };

        let vec_threshold = query_vec.as_ref().map(|(model_id, _)| {
            config
                .vec_threshold_override
                .unwrap_or_else(|| default_vec_threshold(model_id))
        });

        let vec_map: HashMap<String, f32> = vec_hits.into_iter().collect();

        // 2. Execute BM25 + vocab lookup + candidate hydration on one read-only SQLite connection.
        let qt = query_tokens.clone();
        let scopes_for_db = db_scopes.clone();
        let vec_ids: Vec<String> = vec_map.keys().cloned().collect();
        let include_history = req.include_history;
        let has_time_range = !req.time_range.is_empty();

        let (bm25_hits, corpus_n, term_dfs, mut records_by_id, superseded_extras) = store
            .read(&handle, move |conn| {
                let bm25_hits = if !db_fts_rebuilding && let Some(fts_expr) = qt.to_fts5_match() {
                    search_fts_top_k(conn, &fts_expr, &scopes_for_db, CANDIDATE_TOP_K)?
                } else {
                    Vec::new()
                };

                let corpus_n = fts_doc_count(conn)?;
                let term_dfs = if !qt.is_empty() && !db_fts_rebuilding {
                    fts_term_doc_freqs(conn, qt.column, &qt.tokens)?
                } else {
                    HashMap::new()
                };

                let mut union_ids: HashSet<String> = HashSet::new();
                for (id, _) in &bm25_hits {
                    union_ids.insert(id.clone());
                }
                for id in &vec_ids {
                    union_ids.insert(id.clone());
                }

                // Time-range-only search (empty lexical query) lists records directly from DB.
                if qt.is_empty() && has_time_range {
                    for s in &scopes_for_db {
                        for r in list_records(conn, Some(s), Some(RecordStatus::Active), 200)? {
                            union_ids.insert(r.id);
                        }
                    }
                }

                let id_vec: Vec<String> = union_ids.into_iter().collect();
                let records_by_id = get_records_by_ids(conn, &id_vec)?;

                // When `include_history` is requested, scan superseded records too because FTS5 only
                // indexes `active` records — queries for old/replaced terms must still find them.
                let mut superseded_extras = Vec::new();
                if include_history {
                    for s in &scopes_for_db {
                        let old = list_records(conn, Some(s), Some(RecordStatus::Superseded), 500)?;
                        superseded_extras.extend(old);
                    }
                }

                Ok((
                    bm25_hits,
                    corpus_n,
                    term_dfs,
                    records_by_id,
                    superseded_extras,
                ))
            })
            .await?;

        let mut bm25_rank_map: HashMap<String, (usize, f64)> = HashMap::new();
        for (idx, (id, score)) in bm25_hits.into_iter().enumerate() {
            bm25_rank_map.insert(id, (idx + 1, score));
        }

        // Merge any matching superseded records into `records_by_id`.
        for rec in superseded_extras {
            if records_by_id.contains_key(&rec.id) {
                continue;
            }
            let lex_hit = if !query_tokens.is_empty() {
                let (cov, _) = compute_lexical_coverage(
                    &query_tokens,
                    &rec.content,
                    rec.topic.as_deref(),
                    corpus_n,
                    &term_dfs,
                );
                cov > 0.0
            } else {
                has_time_range
            };
            if lex_hit {
                records_by_id.insert(rec.id.clone(), rec);
            }
        }

        for (rec_id, rec) in records_by_id {
            if req.exclude_record_ids.contains(&rec_id) {
                continue;
            }
            let status_allowed = rec.status == RecordStatus::Active
                || (req.include_history && rec.status == RecordStatus::Superseded);
            if !status_allowed {
                continue;
            }
            if !req.include_history && is_expired(rec.valid_until.as_deref(), &now) {
                continue;
            }
            if !req.time_range.matches_record(&rec) {
                continue;
            }

            let (bm25_rank, bm25_score) = bm25_rank_map
                .get(&rec_id)
                .map(|(r, s)| (Some(*r), Some(*s)))
                .unwrap_or((None, None));
            let vec_cosine = vec_map.get(&rec_id).copied();

            let (lexical_coverage, max_matched_idf) = compute_lexical_coverage(
                &query_tokens,
                &rec.content,
                rec.topic.as_deref(),
                corpus_n,
                &term_dfs,
            );

            let passed_vec_gate = match (vec_cosine, vec_threshold) {
                (Some(cos), Some(thr)) => cos >= thr,
                _ => false,
            };
            let passed_lex_gate = if query_tokens.is_empty() {
                // Pure time-range search without query terms passes when time_range matched above.
                !req.time_range.is_empty()
            } else {
                lexical_coverage >= config.cov_threshold
                    && (corpus_n < SMALL_CORPUS_N_THRESHOLD || max_matched_idf >= config.idf_floor)
            };

            all_candidates.push(DbCandidate {
                record: rec,
                handle: Arc::clone(&handle),
                bm25_rank,
                bm25_score,
                vec_cosine,
                lexical_coverage,
                max_matched_idf,
                passed_vec_gate,
                passed_lex_gate,
            });
        }
    }

    // Assign global 1-based vector ranks sorted by cosine DESC across all DBs.
    let mut vec_order: Vec<(usize, f32)> = all_candidates
        .iter()
        .enumerate()
        .filter_map(|(idx, c)| c.vec_cosine.map(|cos| (idx, cos)))
        .collect();
    vec_order.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut vec_ranks: HashMap<usize, usize> = HashMap::with_capacity(vec_order.len());
    for (rank_zero, (cand_idx, _)) in vec_order.into_iter().enumerate() {
        vec_ranks.insert(cand_idx, rank_zero + 1);
    }

    // Gate + RRF score.
    let mut gated_indices: Vec<(usize, f32)> = Vec::new();
    let mut debug_entries: Vec<RecallCandidateDebug> = Vec::with_capacity(all_candidates.len());

    for (idx, cand) in all_candidates.iter().enumerate() {
        let vec_rank = vec_ranks.get(&idx).copied();
        let mut rrf = 0.0_f32;
        if let Some(r) = cand.bm25_rank {
            rrf += 1.0 / (RRF_K + r as f32);
        }
        if let Some(r) = vec_rank {
            rrf += 1.0 / (RRF_K + r as f32);
        }
        // Fallback score for history-scan or pure time-range records not in FTS/vector top-K.
        if rrf == 0.0 {
            rrf = (cand.lexical_coverage * 0.01).max(0.001);
        }

        let passed = !req.apply_gate || cand.passed_vec_gate || cand.passed_lex_gate;
        let drop_reason = if !passed {
            Some("below_vec_and_lex_gates".to_owned())
        } else {
            None
        };
        if passed {
            gated_indices.push((idx, rrf));
        }

        debug_entries.push(RecallCandidateDebug {
            record_id: cand.record.id.clone(),
            scope: cand.record.scope.display_label(),
            content_preview: preview_text(&cand.record.content, 80),
            bm25_rank: cand.bm25_rank,
            bm25_score: cand.bm25_score,
            vec_rank,
            vec_cosine: cand.vec_cosine,
            lexical_coverage: cand.lexical_coverage,
            max_matched_idf: cand.max_matched_idf,
            passed_vec_gate: cand.passed_vec_gate,
            passed_lex_gate: cand.passed_lex_gate,
            rrf_score: rrf,
            selected: false,
            drop_reason,
        });
    }

    // On exact RRF ties (typically BM25-only #k vs vector-only #k), prefer exact lexical gate
    // matches before vector-only candidates so exact code/entity queries stay ranked #1.
    gated_indices.sort_by(|&(ia, sa), &(ib, sb)| {
        sb.total_cmp(&sa)
            .then_with(|| {
                all_candidates[ib]
                    .passed_lex_gate
                    .cmp(&all_candidates[ia].passed_lex_gate)
            })
            .then_with(|| {
                all_candidates[ib]
                    .lexical_coverage
                    .total_cmp(&all_candidates[ia].lexical_coverage)
            })
            .then_with(|| {
                all_candidates[ib]
                    .vec_cosine
                    .unwrap_or(-1.0)
                    .total_cmp(&all_candidates[ia].vec_cosine.unwrap_or(-1.0))
            })
            .then_with(|| {
                all_candidates[ib]
                    .record
                    .updated_at
                    .cmp(&all_candidates[ia].record.updated_at)
            })
    });

    let mut used_tokens = 0usize;
    let mut selected_indices: Vec<(usize, f32)> = Vec::new();
    for (idx, score) in gated_indices {
        if selected_indices.len() >= req.max_items {
            debug_entries[idx].drop_reason = Some("max_items_limit".to_owned());
            continue;
        }
        if let Some(budget) = req.token_budget {
            let cost = estimate_tokens(&all_candidates[idx].record.content) + 12;
            if !selected_indices.is_empty() && used_tokens + cost > budget {
                debug_entries[idx].drop_reason = Some("token_budget_exceeded".to_owned());
                continue;
            }
            used_tokens += cost;
        }
        debug_entries[idx].selected = true;
        selected_indices.push((idx, score));
    }

    let mut hits = Vec::with_capacity(selected_indices.len());
    for (idx, score) in selected_indices {
        let cand = &all_candidates[idx];
        let history = if req.include_history {
            let rec_id = cand.record.id.clone();
            store
                .read(&cand.handle, move |conn| {
                    load_supersede_history(conn, &rec_id, 10)
                })
                .await?
        } else {
            Vec::new()
        };
        hits.push(RecallHit {
            record: cand.record.clone(),
            score,
            history,
        });
    }

    debug_entries.sort_by(|a, b| {
        b.selected
            .cmp(&a.selected)
            .then_with(|| b.rrf_score.total_cmp(&a.rrf_score))
    });

    Ok(RecallOutcome {
        hits,
        skipped_stopword_only: false,
        fts_degraded,
        vec_degraded,
        debug: debug_entries,
    })
}

pub(crate) async fn ensure_vector_cache_loaded(
    store: &StoreManager,
    handle: &Arc<DbHandle>,
    model_id: &str,
) -> StoreResult<()> {
    if handle.writer().vector_cache().is_loaded_for(model_id) {
        return Ok(());
    }
    let model = model_id.to_owned();
    let entries = store
        .read(handle, move |conn| load_all_vectors_for_model(conn, &model))
        .await?;
    handle
        .writer()
        .vector_cache()
        .replace_all(model_id.to_owned(), entries);
    Ok(())
}

fn preview_text(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// Helper used by query builders to confirm whether a column is single-char Han.
#[allow(dead_code)]
pub(crate) fn is_uni_query(query: &QueryTokens) -> bool {
    query.column == QueryColumn::Uni
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::{
        embedding::{BoxFuture, EmbeddingError, quantize_i8},
        model::{RecordKind, RecordOrigin, RecordStatus},
        store::writer::{ApplyBatchRequest, BatchWriteOp, NewRecordInput, WriteCommand},
    };

    struct StubEmbedding;

    impl EmbeddingBackend for StubEmbedding {
        fn model_id(&self) -> &str {
            "local:potion-multilingual-128M"
        }

        fn kind(&self) -> &'static str {
            "stub"
        }

        fn dims(&self) -> usize {
            4
        }

        fn embed_query<'a>(
            &'a self,
            text: &'a str,
        ) -> BoxFuture<'a, Result<Vec<f32>, EmbeddingError>> {
            let v = stub_vec(text);
            Box::pin(async move { Ok(v) })
        }

        fn embed_passages<'a>(
            &'a self,
            texts: &'a [String],
        ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbeddingError>> {
            let out: Vec<Vec<f32>> = texts.iter().map(|t| stub_vec(t)).collect();
            Box::pin(async move { Ok(out) })
        }
    }

    fn stub_vec(text: &str) -> Vec<f32> {
        if text.contains("咖啡") || text.contains("美式") || text.contains("饮品") {
            vec![0.95, 0.25, 0.0, 0.0]
        } else if text.contains("pnpm") || text.contains("包管理") {
            vec![0.0, 0.0, 0.98, 0.15]
        } else {
            vec![0.0, 0.99, 0.0, 0.0]
        }
    }

    #[tokio::test]
    async fn hybrid_recall_gates_irrelevant_queries_and_supports_idf_floor_and_history() {
        let dir = TempDir::new().unwrap();
        let store = StoreManager::open(dir.path().to_path_buf()).unwrap();
        let cfg = MemoryConfig::default();

        // Populate 12 active records so N >= 10 activates the IDF floor check.
        let mut ops = vec![
            BatchWriteOp::Add(NewRecordInput {
                id: None,
                kind: RecordKind::Preference,
                topic: Some("coffee".into()),
                content: "早上习惯喝冰美式咖啡".into(),
                origin: RecordOrigin::Explicit,
                status: RecordStatus::Active,
                sensitive: false,
                occurred_at: None,
                valid_from: "2026-01-01T00:00:00Z".into(),
                valid_until: None,
                evidence: Vec::new(),
                code_refs: Vec::new(),
            }),
            BatchWriteOp::Add(NewRecordInput {
                id: None,
                kind: RecordKind::Preference,
                topic: Some("pkg_manager".into()),
                content: "前端项目用 yarn 管理依赖".into(),
                origin: RecordOrigin::Explicit,
                status: RecordStatus::Active,
                sensitive: false,
                occurred_at: None,
                valid_from: "2025-01-01T00:00:00Z".into(),
                valid_until: None,
                evidence: Vec::new(),
                code_refs: Vec::new(),
            }),
        ];
        // Add 10 records all containing "项目" so "项目" becomes a common low-IDF bigram.
        for i in 0..10 {
            ops.push(BatchWriteOp::Add(NewRecordInput {
                id: None,
                kind: RecordKind::Fact,
                topic: None,
                content: format!("项目编号 alpha_{i} 部署在上海"),
                origin: RecordOrigin::Inferred,
                status: RecordStatus::Active,
                sensitive: false,
                occurred_at: None,
                valid_from: "2026-01-05T00:00:00Z".into(),
                valid_until: None,
                evidence: Vec::new(),
                code_refs: Vec::new(),
            }));
        }
        let batch = store
            .global()
            .writer()
            .send_and_wait(|reply| WriteCommand::ApplyBatch {
                req: ApplyBatchRequest {
                    scope: Scope::owner(),
                    expected_write_seq: None,
                    expected_revisions: Vec::new(),
                    ops,
                    actor: "user".into(),
                    extractor_version: None,
                    reason: None,
                    cursor_advance: None,
                    profile_budget: 1500,
                },
                reply,
            })
            .await
            .unwrap();
        let coffee_id = batch.added_ids[0].clone();
        let yarn_id = batch.added_ids[1].clone();

        // Store int8 vector for coffee record so synonym query ("饮品") hits via vector gate.
        let (scale, q_bytes) = quantize_i8(&stub_vec("早上习惯喝冰美式咖啡"));
        store
            .global()
            .writer()
            .send_and_wait(|reply| WriteCommand::UpsertVectors {
                model_id: "local:potion-multilingual-128M".into(),
                entries: vec![(coffee_id.clone(), 4, scale, q_bytes)],
                reply,
            })
            .await
            .unwrap();

        let backend: Arc<dyn EmbeddingBackend> = Arc::new(StubEmbedding);

        // 1. Stopword-only L2 query skips cleanly.
        let skipped = recall(
            &store,
            Some(&backend),
            &cfg,
            &RecallRequest {
                scopes: vec![Scope::owner()],
                query: "好的，继续".into(),
                time_range: TimeRange::default(),
                include_history: false,
                token_budget: Some(400),
                max_items: 8,
                exclude_record_ids: HashSet::new(),
                apply_gate: true,
                skip_if_empty_tokens: true,
            },
        )
        .await
        .unwrap();
        assert!(skipped.skipped_stopword_only);
        assert!(skipped.hits.is_empty());

        // 2. Single common bigram ("项目", appears in 11/12 docs) must be rejected by IDF floor.
        let common_rejected = recall(
            &store,
            None,
            &cfg,
            &RecallRequest {
                scopes: vec![Scope::owner()],
                query: "项目".into(),
                time_range: TimeRange::default(),
                include_history: false,
                token_budget: Some(400),
                max_items: 8,
                exclude_record_ids: HashSet::new(),
                apply_gate: true,
                skip_if_empty_tokens: true,
            },
        )
        .await
        .unwrap();
        assert!(
            common_rejected.hits.is_empty(),
            "high-df single token should be blocked by τ_idf_floor when N >= 10"
        );

        // 3. Synonym query with zero lexical overlap ("饮品") passes via vector cosine gate.
        let syn = recall(
            &store,
            Some(&backend),
            &cfg,
            &RecallRequest {
                scopes: vec![Scope::owner()],
                query: "推荐什么饮品".into(),
                time_range: TimeRange::default(),
                include_history: false,
                token_budget: Some(400),
                max_items: 8,
                exclude_record_ids: HashSet::new(),
                apply_gate: true,
                skip_if_empty_tokens: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(syn.hits.len(), 1);
        assert_eq!(syn.hits[0].record.id, coffee_id);

        // 4. Supersede yarn -> pnpm, then verify `include_history: true` finds old "yarn" query.
        store
            .global()
            .writer()
            .send_and_wait(|reply| WriteCommand::ApplyBatch {
                req: ApplyBatchRequest {
                    scope: Scope::owner(),
                    expected_write_seq: None,
                    expected_revisions: Vec::new(),
                    ops: vec![BatchWriteOp::Supersede {
                        old_id: yarn_id.clone(),
                        replacement: NewRecordInput {
                            id: None,
                            kind: RecordKind::Preference,
                            topic: Some("pkg_manager".into()),
                            content: "前端项目改用 pnpm 管理依赖".into(),
                            origin: RecordOrigin::Explicit,
                            status: RecordStatus::Active,
                            sensitive: false,
                            occurred_at: None,
                            valid_from: "2026-06-01T00:00:00Z".into(),
                            valid_until: None,
                            evidence: Vec::new(),
                            code_refs: Vec::new(),
                        },
                    }],
                    actor: "user".into(),
                    extractor_version: None,
                    reason: None,
                    cursor_advance: None,
                    profile_budget: 1500,
                },
                reply,
            })
            .await
            .unwrap();

        let no_hist = recall(
            &store,
            None,
            &cfg,
            &RecallRequest {
                scopes: vec![Scope::owner()],
                query: "yarn".into(),
                time_range: TimeRange::default(),
                include_history: false,
                token_budget: None,
                max_items: 8,
                exclude_record_ids: HashSet::new(),
                apply_gate: true,
                skip_if_empty_tokens: false,
            },
        )
        .await
        .unwrap();
        assert!(no_hist.hits.is_empty());

        let with_hist = recall(
            &store,
            None,
            &cfg,
            &RecallRequest {
                scopes: vec![Scope::owner()],
                query: "yarn".into(),
                time_range: TimeRange::default(),
                include_history: true,
                token_budget: None,
                max_items: 8,
                exclude_record_ids: HashSet::new(),
                apply_gate: true,
                skip_if_empty_tokens: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(with_hist.hits.len(), 1);
        assert_eq!(with_hist.hits[0].record.id, yarn_id);

        store.shutdown().await;
    }
}
