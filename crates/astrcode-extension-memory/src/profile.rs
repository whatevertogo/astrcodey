//! Resident System Prompt compiler (`PromptBuild`):
//! - Priority order: Soul > Safety Constraints (health/constraint, never clustered) > Profile
//!   (anti-chaining agglomerative clustering / Jaccard dedup) > Active Memos > Queryable Catalog.
//! - Two-stage soft quotas + deterministic UUID tie-breaking + fingerprint excluding
//!   `last_accessed_at` / `access_count` to preserve LLM Prefix Cache stability.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use parking_lot::Mutex;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    db::{DbResult, MemoryDb, char_prefix},
    embedding::cosine_similarity,
    memory_index::{MultiNamespaceIndexCache, NamespaceIndex},
    model::{MemoStatus, MemoryDomain, MemoryKind, MemoryRecord},
    tokenizer::tokenize_bm25,
};

const MAX_FROZEN_SESSIONS: usize = 128;
const MAX_CLUSTER_INPUT: usize = 96;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CompiledProfile {
    pub fingerprint: String,
    pub prompt_text: String,
    pub catalog_summary: String,
    pub structured_json: String,
}

struct FrozenSessionEntry {
    epoch: u64,
    compiled: Option<CompiledProfile>,
    last_used_tick: u64,
}

#[derive(Default)]
struct FreezeCacheState {
    sessions: HashMap<String, FrozenSessionEntry>,
    clock: u64,
}

impl FreezeCacheState {
    fn next_tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    fn evict_if_full(&mut self, incoming_session: &str) {
        if !self.sessions.contains_key(incoming_session)
            && self.sessions.len() >= MAX_FROZEN_SESSIONS
            && let Some(evict_key) = self
                .sessions
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_tick)
                .map(|(k, _)| k.clone())
        {
            self.sessions.remove(&evict_key);
        }
    }
}

/// Bounded session-scoped frozen resident block cache keyed by `session_id` + `compact_epoch`
/// so mid-session writes or access reinforcement never invalidate the LLM Prefix Cache while
/// preventing unbounded memory growth and stale epoch leaks.
#[derive(Default)]
pub(crate) struct SessionProfileFreezeCache {
    state: Mutex<FreezeCacheState>,
}

impl SessionProfileFreezeCache {
    pub(crate) fn advance_epoch(&self, session_id: &str) -> u64 {
        let mut state = self.state.lock();
        state.evict_if_full(session_id);
        let tick = state.next_tick();
        let entry = state
            .sessions
            .entry(session_id.to_owned())
            .or_insert(FrozenSessionEntry {
                epoch: 0,
                compiled: None,
                last_used_tick: tick,
            });
        entry.epoch = entry.epoch.wrapping_add(1);
        entry.compiled = None;
        entry.last_used_tick = tick;
        entry.epoch
    }

    /// Invalidates any preloaded or frozen profile for `session_id` (e.g. when a session is
    /// rebound to a different namespace via `memory.session.bind@1`).
    pub(crate) fn invalidate_session(&self, session_id: &str) {
        self.advance_epoch(session_id);
    }

    pub(crate) fn get_or_compile(
        &self,
        session_id: &str,
        compile: impl FnOnce() -> DbResult<CompiledProfile>,
    ) -> DbResult<CompiledProfile> {
        let observed_epoch = {
            let mut state = self.state.lock();
            let tick = state.next_tick();
            if let Some(entry) = state.sessions.get_mut(session_id) {
                entry.last_used_tick = tick;
                if let Some(ref hit) = entry.compiled {
                    return Ok(hit.clone());
                }
                entry.epoch
            } else {
                0
            }
        };

        let compiled = compile()?;

        let mut state = self.state.lock();
        let current_epoch = state.sessions.get(session_id).map_or(0, |e| e.epoch);
        if current_epoch == observed_epoch {
            state.evict_if_full(session_id);
            let tick = state.next_tick();
            let entry = state
                .sessions
                .entry(session_id.to_owned())
                .or_insert(FrozenSessionEntry {
                    epoch: observed_epoch,
                    compiled: None,
                    last_used_tick: tick,
                });
            if entry.epoch == observed_epoch {
                entry.compiled = Some(compiled.clone());
                entry.last_used_tick = tick;
            }
        }
        Ok(compiled)
    }

    pub(crate) fn preload(
        &self,
        session_id: &str,
        compile: impl FnOnce() -> DbResult<CompiledProfile>,
    ) -> DbResult<()> {
        let _ = self.get_or_compile(session_id, compile)?;
        Ok(())
    }

    pub(crate) fn reset(&self) {
        self.state.lock().sessions.clear();
    }
}

struct LiveCompiledProfile {
    compiled: CompiledProfile,
    primary_fingerprint: String,
    safety_lines: Vec<String>,
    overlay_lines: Vec<String>,
}

/// Compiles the live resident profile purely from current database state (ignoring persisted
/// snapshots). Used by `rebuild_profile_snapshot` so rebuilding always recomputes from live
/// memories.
pub(crate) fn compile_live_resident_profile(
    db: &MemoryDb,
    index_cache: &MultiNamespaceIndexCache,
    primary_namespace: &str,
    overlay_namespaces: &[String],
    budget_chars: usize,
) -> DbResult<CompiledProfile> {
    compile_live_profile_parts(
        db,
        index_cache,
        primary_namespace,
        overlay_namespaces,
        budget_chars,
    )
    .map(|parts| parts.compiled)
}

/// Compiles the resident profile for `PromptBuild` / `GET /profile`, applying an active
/// `profile_snapshots` entry when either:
/// - The latest snapshot is an explicit rollback (`rollback_to_v*`), OR
/// - The latest snapshot matches the current primary-namespace corpus fingerprint.
pub(crate) fn compile_resident_profile(
    db: &MemoryDb,
    index_cache: &MultiNamespaceIndexCache,
    primary_namespace: &str,
    overlay_namespaces: &[String],
    budget_chars: usize,
) -> DbResult<CompiledProfile> {
    let budget = budget_chars.max(200);
    let live = compile_live_profile_parts(
        db,
        index_cache,
        primary_namespace,
        overlay_namespaces,
        budget,
    )?;

    if let Some(snap) = db.latest_profile_snapshot(primary_namespace)?
        && !snap.rendered_prompt.trim().is_empty()
        && (snap.reason.starts_with("rollback_to_v")
            || snap.fingerprint == live.primary_fingerprint)
    {
        let mut prompt_text = snap.rendered_prompt.trim().to_owned();
        if !prompt_text.ends_with('\n') {
            prompt_text.push('\n');
        }

        // Preserve any active safety constraints added after the snapshot was captured.
        let missing_safety: Vec<&String> = live
            .safety_lines
            .iter()
            .filter(|line| !prompt_text.contains(line.trim()))
            .collect();
        if !missing_safety.is_empty() {
            prompt_text.push_str("\n### Core Constraints & Safety\n");
            for line in missing_safety {
                prompt_text.push_str(line);
            }
        }

        // Append overlay workspace context when compiling a multi-scope session over a
        // primary-namespace snapshot.
        if !live.overlay_lines.is_empty() {
            let mut remaining = budget.saturating_sub(prompt_text.chars().count());
            let mut added_header = false;
            for line in &live.overlay_lines {
                let len = line.chars().count();
                let header_cost = if added_header { 0 } else { 24 };
                if len + header_cost <= remaining {
                    if !added_header {
                        prompt_text.push_str("\n### Workspace Context\n");
                        added_header = true;
                        remaining = remaining.saturating_sub(header_cost);
                    }
                    prompt_text.push_str(line);
                    remaining = remaining.saturating_sub(len);
                }
            }
        }

        let mut hasher = Sha256::new();
        update_len_prefixed(&mut hasher, live.compiled.fingerprint.as_bytes());
        hasher.update(snap.version.to_le_bytes());
        update_len_prefixed(&mut hasher, prompt_text.as_bytes());
        let fingerprint = astrcode_extension_sdk::types::encode_lower_hex(&hasher.finalize());

        return Ok(CompiledProfile {
            fingerprint,
            prompt_text,
            catalog_summary: live.compiled.catalog_summary,
            structured_json: snap.structured_json,
        });
    }

    Ok(live.compiled)
}

fn compile_live_profile_parts(
    db: &MemoryDb,
    index_cache: &MultiNamespaceIndexCache,
    primary_namespace: &str,
    overlay_namespaces: &[String],
    budget_chars: usize,
) -> DbResult<LiveCompiledProfile> {
    let budget = budget_chars.max(200);
    let soul = db.get_soul(primary_namespace)?;
    let memos = db.list_memos(primary_namespace, Some(MemoStatus::Open), 20)?;

    let mut all_scopes = vec![primary_namespace.to_owned()];
    for extra in overlay_namespaces {
        if !all_scopes.contains(extra) {
            all_scopes.push(extra.clone());
        }
    }

    let mut all_records = Vec::new();
    let mut primary_records = Vec::new();
    let mut loaded_indexes = Vec::with_capacity(all_scopes.len());
    for (idx_pos, ns) in all_scopes.iter().enumerate() {
        let idx = index_cache.get_or_load(db, ns)?;
        if idx_pos == 0 {
            primary_records.extend(idx.slot_notes.iter().cloned());
        }
        all_records.extend(idx.slot_notes.iter().cloned());
        loaded_indexes.push(idx);
    }

    // Deterministic canonical ordering (explicitly excludes `last_accessed_at` / `access_count`).
    let sort_canonical = |recs: &mut [MemoryRecord]| {
        recs.sort_by(|a, b| {
            priority_score(b)
                .partial_cmp(&priority_score(a))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.recorded_at.cmp(&a.recorded_at))
                .then_with(|| a.id.cmp(&b.id))
        });
    };
    sort_canonical(&mut all_records);
    sort_canonical(&mut primary_records);

    // Partition into isolated Safety Domain (never clustered) vs Profile vs Relationships/Episodic.
    let mut safety_items: Vec<&MemoryRecord> = Vec::new();
    let mut profile_items: Vec<&MemoryRecord> = Vec::new();
    let mut relation_items: Vec<&MemoryRecord> = Vec::new();
    let mut overlay_lines: Vec<String> = Vec::new();

    for rec in &all_records {
        if rec.namespace != primary_namespace && !rec.domain.is_safety_domain() {
            overlay_lines.push(format!("- {}\n", format_single_profile_line(rec)));
        }
        if rec.domain.is_safety_domain() {
            safety_items.push(rec);
        } else if matches!(
            rec.domain,
            MemoryDomain::Identity
                | MemoryDomain::Preference
                | MemoryDomain::ProjectCtx
                | MemoryDomain::Decision
        ) || rec.kind == MemoryKind::Semantic
        {
            profile_items.push(rec);
        } else if rec.domain == MemoryDomain::Relationship || rec.importance >= 7 {
            relation_items.push(rec);
        }
    }

    // Compress non-safety profile items using anti-chaining agglomerative clustering across all
    // loaded namespace vector spaces (or precomputed lexical token Jaccard).
    let compressed_profile = compress_records_clustered(&profile_items, &loaded_indexes);
    let compressed_relations = compress_records_clustered(&relation_items, &loaded_indexes);

    // Two-stage soft quota allocation.
    let q_soul_safety = (budget * 30) / 100;
    let q_profile = (budget * 40) / 100;
    let q_rel_memo = (budget * 20) / 100;
    let q_catalog = budget.saturating_sub(q_soul_safety + q_profile + q_rel_memo);

    let mut soul_safety_block = String::new();
    if let Some(ref s) = soul
        && !s.content.trim().is_empty()
    {
        soul_safety_block.push_str("### Soul\n");
        soul_safety_block.push_str(char_prefix(s.content.trim(), q_soul_safety / 2));
        soul_safety_block.push('\n');
    }
    let mut safety_lines = Vec::new();
    if !safety_items.is_empty() {
        soul_safety_block.push_str("### Core Constraints & Safety\n");
        for item in &safety_items {
            let line = format!("- [{}] {}\n", item.domain.as_str(), item.content);
            safety_lines.push(line.clone());
            if soul_safety_block.chars().count() + line.chars().count() <= q_soul_safety {
                soul_safety_block.push_str(&line);
            }
        }
    }

    let mut profile_lines_kept = Vec::new();
    let mut profile_used = 0usize;
    let mut profile_overflow = Vec::new();
    for line in compressed_profile {
        let formatted = format!("- {line}\n");
        let len = formatted.chars().count();
        if profile_used + len <= q_profile {
            profile_used += len;
            profile_lines_kept.push(formatted);
        } else {
            profile_overflow.push(formatted);
        }
    }

    let mut rel_memo_block = String::new();
    if !memos.is_empty() {
        rel_memo_block.push_str("### Active Memos\n");
        for m in memos.iter().take(6) {
            let due = m
                .due_at
                .as_deref()
                .map(|d| format!(" (due {d})"))
                .unwrap_or_default();
            let line = format!("- [p{}] {}{}\n", m.priority, m.title, due);
            if rel_memo_block.chars().count() + line.chars().count() <= q_rel_memo {
                rel_memo_block.push_str(&line);
            }
        }
    }
    if !compressed_relations.is_empty() {
        let mut added_header = false;
        for line in &compressed_relations {
            let formatted = format!("- {line}\n");
            let header_cost = if added_header { 0 } else { 28 };
            if rel_memo_block.chars().count() + header_cost + formatted.chars().count()
                <= q_rel_memo
            {
                if !added_header {
                    rel_memo_block.push_str("### Key Relationships & Events\n");
                    added_header = true;
                }
                rel_memo_block.push_str(&formatted);
            }
        }
    }

    // Stage 2: return unused quota to shared pool for overflow profile entries.
    let stage1_used = soul_safety_block.chars().count()
        + profile_used
        + rel_memo_block.chars().count()
        + q_catalog;
    let mut remaining = budget.saturating_sub(stage1_used);
    for formatted in profile_overflow {
        let len = formatted.chars().count();
        if len <= remaining {
            remaining -= len;
            profile_lines_kept.push(formatted);
        }
    }

    // Build Queryable Catalog from full corpus (subjects, domains, memory_key prefixes, entities).
    let catalog_summary = build_queryable_catalog(&all_records, q_catalog.max(120));

    let mut prompt_text = String::new();
    if !soul_safety_block.is_empty() {
        prompt_text.push_str(&soul_safety_block);
    }
    if !profile_lines_kept.is_empty() {
        if !prompt_text.is_empty() {
            prompt_text.push('\n');
        }
        prompt_text.push_str("### Profile\n");
        for l in &profile_lines_kept {
            prompt_text.push_str(l);
        }
    }
    if !rel_memo_block.is_empty() {
        if !prompt_text.is_empty() {
            prompt_text.push('\n');
        }
        prompt_text.push_str(&rel_memo_block);
    }
    if !catalog_summary.is_empty() {
        if !prompt_text.is_empty() {
            prompt_text.push('\n');
        }
        prompt_text.push_str("### Queryable Catalog\n");
        prompt_text.push_str(&catalog_summary);
        prompt_text.push('\n');
    }

    // Deterministic Prefix-Cache-safe fingerprints (never depend on `last_accessed_at`).
    let primary_fingerprint = compute_profile_fingerprint(
        primary_namespace,
        &[],
        soul.as_ref().map(|s| (s.revision, s.content.as_str())),
        &primary_records,
        &memos,
        budget,
    );
    let fingerprint = if overlay_namespaces.is_empty() {
        primary_fingerprint.clone()
    } else {
        compute_profile_fingerprint(
            primary_namespace,
            overlay_namespaces,
            soul.as_ref().map(|s| (s.revision, s.content.as_str())),
            &all_records,
            &memos,
            budget,
        )
    };

    let structured_json = serde_json::to_string_pretty(&serde_json::json!({
        "namespace": primary_namespace,
        "overlayNamespaces": overlay_namespaces,
        "soulRevision": soul.as_ref().map(|s| s.revision).unwrap_or(0),
        "safetyCount": safety_items.len(),
        "profileCount": profile_lines_kept.len(),
        "openMemoCount": memos.len(),
        "totalActiveMemories": all_records.len(),
        "safety": safety_items.iter().map(|r| serde_json::json!({
            "id": r.id, "domain": r.domain, "content": r.content, "evidenceCount": r.evidence_count, "evidenceRefs": r.evidence_refs
        })).collect::<Vec<_>>(),
        "highlights": profile_items.iter().take(20).map(|r| serde_json::json!({
            "id": r.id, "domain": r.domain, "memoryKey": r.memory_key, "content": r.content,
            "evidenceCount": r.evidence_count, "evidenceRefs": r.evidence_refs
        })).collect::<Vec<_>>(),
        "catalog": catalog_summary,
    }))
    .unwrap_or_else(|_| "{}".to_owned());

    Ok(LiveCompiledProfile {
        compiled: CompiledProfile {
            fingerprint,
            prompt_text,
            catalog_summary,
            structured_json,
        },
        primary_fingerprint,
        safety_lines,
        overlay_lines,
    })
}

fn priority_score(rec: &MemoryRecord) -> f32 {
    let imp = f32::from(rec.importance) / 10.0;
    let src = rec.source.weight();
    let safety_boost = if rec.domain.is_safety_domain() {
        2.0
    } else {
        1.0
    };
    imp * src * safety_boost
}

/// Anti-chaining agglomerative clustering using a precomputed O(M²) similarity matrix
/// and incremental cluster-pair statistics:
/// - Merges similar non-safety records while enforcing an all-members minimum floor (`>= 0.72 *
///   min_sim`) so A~B and B~C can never chain unrelated A and C into one cluster.
/// - Picks the medoid (highest average intra-cluster similarity) as lead sentence.
/// - Uses vector cosine similarity across all loaded namespaces, falling back to precomputed
///   lexical token Jaccard when vectors are unavailable.
fn compress_records_clustered(
    records: &[&MemoryRecord],
    loaded_indexes: &[Arc<NamespaceIndex>],
) -> Vec<String> {
    if records.is_empty() {
        return Vec::new();
    }

    let head = &records[..records.len().min(MAX_CLUSTER_INPUT)];
    let tail = &records[head.len()..];
    let m = head.len();

    let mut id_to_vec: HashMap<&str, &[f32]> = HashMap::new();
    let mut populated_model_id: Option<&str> = None;
    for idx in loaded_indexes {
        if idx.vector_space.is_populated() {
            if populated_model_id.is_none() {
                populated_model_id = Some(idx.vector_space.model_id.as_str());
            }
            for (slot, rec) in idx.slot_notes.iter().enumerate() {
                if let Some(vec) = idx.vector_space.vector_for_slot(slot) {
                    id_to_vec.insert(rec.id.as_str(), vec);
                }
            }
        }
    }

    let use_vectors = populated_model_id.is_some();
    let min_sim = if use_vectors {
        if populated_model_id.is_some_and(|mid| mid.starts_with("local:potion")) {
            0.56_f32
        } else {
            0.65_f32
        }
    } else {
        0.50_f32
    };
    let floor_sim = 0.72 * min_sim;

    // Precompute token sets and vectors once in O(M).
    let token_sets: Vec<HashSet<String>> = head
        .iter()
        .map(|r| tokenize_bm25(&r.content, true).into_iter().collect())
        .collect();
    let vecs: Vec<Option<&[f32]>> = head
        .iter()
        .map(|r| id_to_vec.get(r.id.as_str()).copied())
        .collect();

    let jaccard_precomputed = |a: usize, b: usize| -> f32 {
        let sa = &token_sets[a];
        let sb = &token_sets[b];
        if sa.is_empty() || sb.is_empty() {
            return 0.0;
        }
        let inter = sa.intersection(sb).count() as f32;
        let union = (sa.len() + sb.len()) as f32 - inter;
        if union > 0.0 { inter / union } else { 0.0 }
    };

    // Precompute symmetric pairwise similarity matrix once in O(M²).
    let mut sim_matrix = vec![0.0_f32; m * m];
    for i in 0..m {
        sim_matrix[i * m + i] = 1.0;
        for j in (i + 1)..m {
            let s = match (vecs[i], vecs[j]) {
                (Some(va), Some(vb)) if va.len() == vb.len() => cosine_similarity(va, vb),
                _ => jaccard_precomputed(i, j),
            };
            sim_matrix[i * m + j] = s;
            sim_matrix[j * m + i] = s;
        }
    }

    // Maintain incremental cluster-pair sum and min similarity across merges.
    let mut pair_sum = sim_matrix.clone();
    let mut pair_min = sim_matrix.clone();
    let mut clusters: Vec<Vec<usize>> = (0..m).map(|i| vec![i]).collect();
    let mut alive = vec![true; m];

    loop {
        let mut best_pair: Option<(usize, usize, f32)> = None;
        for i in 0..m {
            if !alive[i] {
                continue;
            }
            let len_i = clusters[i].len();
            if len_i >= 4 {
                continue;
            }
            for j in (i + 1)..m {
                if !alive[j] {
                    continue;
                }
                let len_j = clusters[j].len();
                if len_i + len_j > 4 {
                    continue;
                }
                let min_p = pair_min[i * m + j];
                if min_p < floor_sim {
                    continue;
                }
                let avg = pair_sum[i * m + j] / ((len_i * len_j) as f32);
                if avg >= min_sim && best_pair.is_none_or(|(_, _, best_s)| avg > best_s) {
                    best_pair = Some((i, j, avg));
                }
            }
        }
        let Some((i, j, _)) = best_pair else {
            break;
        };

        let merged = std::mem::take(&mut clusters[j]);
        clusters[i].extend(merged);
        alive[j] = false;

        // Update cluster-pair statistics for the newly merged cluster `i` in O(M).
        for k in 0..m {
            if !alive[k] || k == i {
                continue;
            }
            let new_sum = pair_sum[i * m + k] + pair_sum[j * m + k];
            let new_min = pair_min[i * m + k].min(pair_min[j * m + k]);
            pair_sum[i * m + k] = new_sum;
            pair_sum[k * m + i] = new_sum;
            pair_min[i * m + k] = new_min;
            pair_min[k * m + i] = new_min;
        }
    }

    let mut out = Vec::with_capacity(m + tail.len());
    for (ci, cluster) in clusters.into_iter().enumerate() {
        if !alive[ci] || cluster.is_empty() {
            continue;
        }
        if cluster.len() == 1 {
            out.push(format_single_profile_line(head[cluster[0]]));
            continue;
        }
        // Select medoid with highest average similarity to cluster peers (tie-break by record ID).
        let mut medoid_pos = 0usize;
        let mut best_avg = f32::NEG_INFINITY;
        for (pos, &idx_i) in cluster.iter().enumerate() {
            let avg = cluster
                .iter()
                .filter(|&&idx_j| idx_j != idx_i)
                .map(|&idx_j| sim_matrix[idx_i * m + idx_j])
                .sum::<f32>()
                / ((cluster.len() - 1) as f32);
            if avg > best_avg
                || ((avg - best_avg).abs() < 1e-6 && head[idx_i].id < head[cluster[medoid_pos]].id)
            {
                best_avg = avg;
                medoid_pos = pos;
            }
        }
        let lead_idx = cluster[medoid_pos];
        let lead = head[lead_idx];
        let mut combined = format_single_profile_line(lead);
        for (pos, &idx_i) in cluster.iter().enumerate() {
            if pos == medoid_pos {
                continue;
            }
            let peer = head[idx_i];
            if jaccard_precomputed(lead_idx, idx_i) < 0.78 {
                combined.push_str("; ");
                combined.push_str(char_prefix(&peer.content, 80));
            }
        }
        out.push(combined);
    }
    for rec in tail {
        out.push(format_single_profile_line(rec));
    }
    out
}

fn format_single_profile_line(rec: &MemoryRecord) -> String {
    if let Some(ref key) = rec.memory_key {
        format!("[{}] {}", key, rec.content)
    } else {
        format!("[{}] {}", rec.domain.as_str(), rec.content)
    }
}

fn build_queryable_catalog(records: &[MemoryRecord], max_chars: usize) -> String {
    if records.is_empty() {
        return String::new();
    }
    let mut domains: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut key_prefixes: BTreeSet<String> = BTreeSet::new();
    let mut top_entities: BTreeMap<String, usize> = BTreeMap::new();

    for rec in records {
        *domains.entry(rec.domain.as_str()).or_insert(0) += 1;
        if let Some(ref k) = rec.memory_key
            && let Some(prefix) = k.split('.').next()
        {
            key_prefixes.insert(prefix.to_owned());
        }
        for e in &rec.entities {
            *top_entities.entry(e.clone()).or_insert(0) += 1;
        }
    }

    let domain_str = domains
        .iter()
        .map(|(k, v)| format!("{k}({v})"))
        .collect::<Vec<_>>()
        .join(", ");

    let mut entity_pairs: Vec<(String, usize)> = top_entities.into_iter().collect();
    entity_pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let entity_str = entity_pairs
        .into_iter()
        .take(12)
        .map(|(e, _)| e)
        .collect::<Vec<_>>()
        .join(", ");

    let mut summary = format!("Domains: {domain_str}");
    if !key_prefixes.is_empty() {
        let keys = key_prefixes.into_iter().collect::<Vec<_>>().join(", ");
        summary.push_str(&format!(" | Keys: {keys}"));
    }
    if !entity_str.is_empty() {
        summary.push_str(&format!(" | Topics: {entity_str}"));
    }
    if summary.chars().count() > max_chars {
        format!("{}…", char_prefix(&summary, max_chars.saturating_sub(1)))
    } else {
        summary
    }
}

fn update_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn compute_profile_fingerprint(
    primary_namespace: &str,
    overlay_namespaces: &[String],
    soul: Option<(u64, &str)>,
    records: &[MemoryRecord],
    memos: &[crate::model::MemoItem],
    budget: usize,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update((budget as u64).to_le_bytes());
    update_len_prefixed(&mut hasher, primary_namespace.as_bytes());
    hasher.update((overlay_namespaces.len() as u64).to_le_bytes());
    for ns in overlay_namespaces {
        update_len_prefixed(&mut hasher, ns.as_bytes());
    }
    match soul {
        Some((rev, content)) => {
            hasher.update([1u8]);
            hasher.update(rev.to_le_bytes());
            update_len_prefixed(&mut hasher, content.as_bytes());
        },
        None => hasher.update([0u8]),
    }
    hasher.update((records.len() as u64).to_le_bytes());
    for r in records {
        update_len_prefixed(&mut hasher, r.id.as_bytes());
        update_len_prefixed(&mut hasher, r.namespace.as_bytes());
        update_len_prefixed(&mut hasher, r.content.as_bytes());
        update_len_prefixed(&mut hasher, r.domain.as_str().as_bytes());
        hasher.update([r.importance]);
        update_len_prefixed(
            &mut hasher,
            r.memory_key.as_deref().unwrap_or("").as_bytes(),
        );
        hasher.update((r.entities.len() as u64).to_le_bytes());
        for entity in &r.entities {
            update_len_prefixed(&mut hasher, entity.as_bytes());
        }
    }
    hasher.update((memos.len() as u64).to_le_bytes());
    for m in memos {
        update_len_prefixed(&mut hasher, m.id.as_bytes());
        update_len_prefixed(&mut hasher, m.title.as_bytes());
        update_len_prefixed(&mut hasher, m.status.as_str().as_bytes());
        hasher.update([m.priority]);
        update_len_prefixed(&mut hasher, m.due_at.as_deref().unwrap_or("").as_bytes());
    }
    astrcode_extension_sdk::types::encode_lower_hex(&hasher.finalize())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::model::{MemorySource, OWNER_NAMESPACE, UpsertMemoryInput};

    #[test]
    fn profile_keeps_safety_isolated_and_fingerprint_stable_across_access_updates() {
        let dir = TempDir::new().unwrap();
        let db = MemoryDb::open(dir.path()).unwrap();
        db.update_soul(OWNER_NAMESPACE, "叫我小助手，回复简洁直接", "test", None)
            .unwrap();
        let allergy = db
            .upsert_memory(UpsertMemoryInput {
                namespace: OWNER_NAMESPACE.to_owned(),
                kind: MemoryKind::Semantic,
                domain: MemoryDomain::Health,
                subject_id: OWNER_NAMESPACE.to_owned(),
                actor_id: None,
                memory_key: Some("health.allergy".to_owned()),
                content: "对花生严重过敏".to_owned(),
                importance: 10,
                confidence: 1.0,
                source: MemorySource::Manual,
                soft_inferred: false,
                occurred_at: None,
                raw_ref: None,
                replaces: None,
                entities: vec!["花生".to_owned()],
                triples: Vec::new(),
            })
            .unwrap();
        let pref = db
            .upsert_memory(UpsertMemoryInput {
                namespace: OWNER_NAMESPACE.to_owned(),
                kind: MemoryKind::Semantic,
                domain: MemoryDomain::Preference,
                subject_id: OWNER_NAMESPACE.to_owned(),
                actor_id: None,
                memory_key: Some("pref.lang".to_owned()),
                content: "偏好使用 Rust 开发核心服务".to_owned(),
                importance: 8,
                confidence: 1.0,
                source: MemorySource::Manual,
                soft_inferred: false,
                occurred_at: None,
                raw_ref: None,
                replaces: None,
                entities: vec!["rust".to_owned()],
                triples: Vec::new(),
            })
            .unwrap();
        db.upsert_memo(crate::db::UpsertMemoInput {
            namespace: OWNER_NAMESPACE,
            id: None,
            title: "周五续费云主机",
            detail: "",
            priority: 9,
            due_at: Some("2026-12-11"),
            raw_ref: None,
        })
        .unwrap();

        let cache = MultiNamespaceIndexCache::default();
        let first = compile_resident_profile(&db, &cache, OWNER_NAMESPACE, &[], 2000).unwrap();
        assert!(first.prompt_text.contains("### Soul"));
        assert!(first.prompt_text.contains("### Core Constraints & Safety"));
        assert!(first.prompt_text.contains("花生"));
        assert!(first.prompt_text.contains("### Active Memos"));
        assert!(first.prompt_text.contains("### Queryable Catalog"));

        // Access reinforcement updates `last_accessed_at` / `access_count` on non-safety records,
        // and must NOT perturb the Prefix Cache fingerprint.
        db.record_access_reinforcement(&[allergy.id.clone(), pref.id.clone()], true)
            .unwrap();
        let refreshed_pref = db.get_memory(&pref.id).unwrap().unwrap();
        assert_eq!(refreshed_pref.access_count, 1);
        assert!(refreshed_pref.last_accessed_at.is_some());
        cache.invalidate(OWNER_NAMESPACE);
        let second = compile_resident_profile(&db, &cache, OWNER_NAMESPACE, &[], 2000).unwrap();
        assert_eq!(first.fingerprint, second.fingerprint);
        assert_eq!(first.prompt_text, second.prompt_text);
    }

    #[test]
    fn compile_resident_profile_activates_snapshots_and_rollbacks_while_preserving_safety() {
        let dir = TempDir::new().unwrap();
        let db = MemoryDb::open(dir.path()).unwrap();
        db.update_soul(OWNER_NAMESPACE, "保持简明专业", "test", None)
            .unwrap();
        db.upsert_memory(UpsertMemoryInput {
            namespace: OWNER_NAMESPACE.to_owned(),
            kind: MemoryKind::Semantic,
            domain: MemoryDomain::Preference,
            subject_id: OWNER_NAMESPACE.to_owned(),
            actor_id: None,
            memory_key: Some("pref.editor".to_owned()),
            content: "偏好使用 Neovim 编辑代码".to_owned(),
            importance: 8,
            confidence: 1.0,
            source: MemorySource::Manual,
            soft_inferred: false,
            occurred_at: None,
            raw_ref: None,
            replaces: None,
            entities: vec!["neovim".to_owned()],
            triples: Vec::new(),
        })
        .unwrap();

        let cache = MultiNamespaceIndexCache::default();
        let live_v1 =
            compile_live_resident_profile(&db, &cache, OWNER_NAMESPACE, &[], 2000).unwrap();
        let v1 = db
            .save_profile_snapshot(
                OWNER_NAMESPACE,
                &live_v1.fingerprint,
                &live_v1.structured_json,
                "### Soul\nsnapshot-v1-body\n",
                "manual_rebuild",
            )
            .unwrap();

        // Matching fingerprint activates the persisted snapshot.
        let active_v1 = compile_resident_profile(&db, &cache, OWNER_NAMESPACE, &[], 2000).unwrap();
        assert!(active_v1.prompt_text.contains("snapshot-v1-body"));

        // Adding a new safety constraint changes the live fingerprint -> live compilation wins
        // until a rollback explicitly pins v1.
        db.upsert_memory(UpsertMemoryInput {
            namespace: OWNER_NAMESPACE.to_owned(),
            kind: MemoryKind::Semantic,
            domain: MemoryDomain::Health,
            subject_id: OWNER_NAMESPACE.to_owned(),
            actor_id: None,
            memory_key: Some("health.allergy.shellfish".to_owned()),
            content: "对海鲜严重过敏".to_owned(),
            importance: 10,
            confidence: 1.0,
            source: MemorySource::Manual,
            soft_inferred: false,
            occurred_at: None,
            raw_ref: None,
            replaces: None,
            entities: vec!["海鲜".to_owned()],
            triples: Vec::new(),
        })
        .unwrap();
        cache.invalidate(OWNER_NAMESPACE);

        let after_change =
            compile_resident_profile(&db, &cache, OWNER_NAMESPACE, &[], 2000).unwrap();
        assert!(after_change.prompt_text.contains("Neovim"));
        assert!(after_change.prompt_text.contains("海鲜严重过敏"));
        assert!(!after_change.prompt_text.contains("snapshot-v1-body"));

        // Rollback to v1 takes effect even though live fingerprint moved on, while preserving
        // active safety constraints added after v1.
        db.rollback_profile_snapshot(OWNER_NAMESPACE, v1.version)
            .unwrap();
        let rolled = compile_resident_profile(&db, &cache, OWNER_NAMESPACE, &[], 2000).unwrap();
        assert!(rolled.prompt_text.contains("snapshot-v1-body"));
        assert!(
            rolled.prompt_text.contains("海鲜严重过敏"),
            "safety constraints added after snapshot must remain present on rollback"
        );
    }

    #[test]
    fn freeze_cache_bounds_capacity_and_invalidates_rebound_sessions() {
        let cache = SessionProfileFreezeCache::default();
        for i in 0..(MAX_FROZEN_SESSIONS + 16) {
            let sid = format!("sess-{i}");
            let compiled = cache
                .get_or_compile(&sid, || {
                    Ok(CompiledProfile {
                        fingerprint: format!("fp-{i}"),
                        prompt_text: format!("prompt-{i}"),
                        catalog_summary: String::new(),
                        structured_json: "{}".to_owned(),
                    })
                })
                .unwrap();
            assert_eq!(compiled.fingerprint, format!("fp-{i}"));
        }
        assert!(cache.state.lock().sessions.len() <= MAX_FROZEN_SESSIONS);

        let first = cache
            .get_or_compile("bind-sess", || {
                Ok(CompiledProfile {
                    fingerprint: "owner-fp".to_owned(),
                    prompt_text: "owner-secret".to_owned(),
                    catalog_summary: String::new(),
                    structured_json: "{}".to_owned(),
                })
            })
            .unwrap();
        assert_eq!(first.prompt_text, "owner-secret");

        cache.invalidate_session("bind-sess");
        let second = cache
            .get_or_compile("bind-sess", || {
                Ok(CompiledProfile {
                    fingerprint: "group-fp".to_owned(),
                    prompt_text: "group-safe".to_owned(),
                    catalog_summary: String::new(),
                    structured_json: "{}".to_owned(),
                })
            })
            .unwrap();
        assert_eq!(second.prompt_text, "group-safe");
    }
}
