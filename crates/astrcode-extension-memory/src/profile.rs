//! Resident System Prompt compiler (`PromptBuild`):
//! - Priority order: Soul > Safety Constraints (health/constraint, never clustered) > Profile
//!   (anti-chaining agglomerative clustering / Jaccard dedup) > Active Memos > Queryable Catalog.
//! - Two-stage soft quotas + deterministic UUID tie-breaking + fingerprint excluding
//!   `last_accessed_at` / `access_count` to preserve LLM Prefix Cache stability.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use parking_lot::Mutex;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    db::{DbResult, MemoryDb, char_prefix},
    embedding::cosine_similarity,
    memory_index::{MultiNamespaceIndexCache, NamespaceIndex},
    model::{MemoStatus, MemoryDomain, MemoryKind, MemoryRecord},
    tokenizer::token_jaccard,
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CompiledProfile {
    pub fingerprint: String,
    pub prompt_text: String,
    pub catalog_summary: String,
    pub structured_json: String,
}

/// Session-scoped frozen resident block cache keyed by `(session_id, compact_epoch)` so
/// mid-session writes or access reinforcement never invalidate the LLM Prefix Cache.
#[derive(Default)]
pub(crate) struct SessionProfileFreezeCache {
    epochs: Mutex<HashMap<String, u64>>,
    frozen: Mutex<HashMap<(String, u64), CompiledProfile>>,
}

impl SessionProfileFreezeCache {
    pub(crate) fn epoch(&self, session_id: &str) -> u64 {
        self.epochs.lock().get(session_id).copied().unwrap_or(0)
    }

    pub(crate) fn advance_epoch(&self, session_id: &str) -> u64 {
        let mut epochs = self.epochs.lock();
        let next = epochs.get(session_id).copied().unwrap_or(0) + 1;
        epochs.insert(session_id.to_owned(), next);
        next
    }

    pub(crate) fn get_or_compile(
        &self,
        session_id: &str,
        compile: impl FnOnce() -> DbResult<CompiledProfile>,
    ) -> DbResult<CompiledProfile> {
        let epoch = self.epoch(session_id);
        let key = (session_id.to_owned(), epoch);
        if let Some(hit) = self.frozen.lock().get(&key).cloned() {
            return Ok(hit);
        }
        let compiled = compile()?;
        self.frozen.lock().insert(key, compiled.clone());
        Ok(compiled)
    }

    pub(crate) fn preload(
        &self,
        session_id: &str,
        compile: impl FnOnce() -> DbResult<CompiledProfile>,
    ) -> DbResult<()> {
        let epoch = self.epoch(session_id);
        let key = (session_id.to_owned(), epoch);
        if self.frozen.lock().contains_key(&key) {
            return Ok(());
        }
        let compiled = compile()?;
        self.frozen.lock().insert(key, compiled);
        Ok(())
    }

    pub(crate) fn reset(&self) {
        self.epochs.lock().clear();
        self.frozen.lock().clear();
    }
}

pub(crate) fn compile_resident_profile(
    db: &MemoryDb,
    index_cache: &MultiNamespaceIndexCache,
    primary_namespace: &str,
    overlay_namespaces: &[String],
    budget_chars: usize,
) -> DbResult<CompiledProfile> {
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
    let mut loaded_indexes = Vec::new();
    for ns in &all_scopes {
        if let Ok(idx) = index_cache.get_or_load(db, ns) {
            all_records.extend(idx.slot_notes.iter().cloned());
            loaded_indexes.push(idx);
        }
    }

    // Deterministic canonical ordering (explicitly excludes `last_accessed_at` / `access_count`).
    all_records.sort_by(|a, b| {
        priority_score(b)
            .partial_cmp(&priority_score(a))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.recorded_at.cmp(&a.recorded_at))
            .then_with(|| a.id.cmp(&b.id))
    });

    // Partition into isolated Safety Domain (never clustered) vs Profile vs Relationships/Episodic.
    let mut safety_items: Vec<&MemoryRecord> = Vec::new();
    let mut profile_items: Vec<&MemoryRecord> = Vec::new();
    let mut relation_items: Vec<&MemoryRecord> = Vec::new();

    for rec in &all_records {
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

    // Compress non-safety profile items using anti-chaining agglomerative clustering (or lexical
    // dedup).
    let primary_idx = loaded_indexes.first().map(std::sync::Arc::as_ref);
    let compressed_profile = compress_records_clustered(&profile_items, primary_idx);
    let compressed_relations = compress_records_clustered(&relation_items, primary_idx);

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
    if !safety_items.is_empty() {
        soul_safety_block.push_str("### Core Constraints & Safety\n");
        for item in &safety_items {
            let line = format!("- [{}] {}\n", item.domain.as_str(), item.content);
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

    // Deterministic Prefix-Cache-safe fingerprint (never depends on `last_accessed_at`).
    let fingerprint = compute_profile_fingerprint(
        soul.as_ref().map(|s| (s.revision, s.content.as_str())),
        &all_records,
        &memos,
        budget,
    );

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

    Ok(CompiledProfile {
        fingerprint,
        prompt_text,
        catalog_summary,
        structured_json,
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

/// Anti-chaining agglomerative clustering:
/// - Merges similar non-safety records while enforcing an all-members minimum cosine floor (`>=
///   0.72 * min_sim`) so A~B and B~C can never chain unrelated A and C into one cluster.
/// - Picks the medoid (highest average intra-cluster similarity) as lead sentence.
/// - Falls back to lexical token Jaccard when vectors are unavailable.
fn compress_records_clustered(
    records: &[&MemoryRecord],
    primary_idx: Option<&NamespaceIndex>,
) -> Vec<String> {
    if records.is_empty() {
        return Vec::new();
    }

    let id_to_slot: HashMap<&str, usize> = primary_idx
        .map(|idx| {
            idx.slot_notes
                .iter()
                .enumerate()
                .map(|(s, r)| (r.id.as_str(), s))
                .collect()
        })
        .unwrap_or_default();

    let use_vectors = primary_idx.is_some_and(|idx| idx.vector_space.is_populated());
    let min_sim = if use_vectors {
        if primary_idx.is_some_and(|i| i.vector_space.model_id.starts_with("local:potion")) {
            0.56_f32
        } else {
            0.65_f32
        }
    } else {
        0.50_f32
    };
    let floor_sim = 0.72 * min_sim;

    let sim_between = |a: &MemoryRecord, b: &MemoryRecord| -> f32 {
        if use_vectors
            && let Some(idx) = primary_idx
            && let (Some(&sa), Some(&sb)) =
                (id_to_slot.get(a.id.as_str()), id_to_slot.get(b.id.as_str()))
            && let (Some(va), Some(vb)) = (
                idx.vector_space.vector_for_slot(sa),
                idx.vector_space.vector_for_slot(sb),
            )
        {
            return cosine_similarity(va, vb);
        }
        token_jaccard(&a.content, &b.content)
    };

    let mut clusters: Vec<Vec<usize>> = (0..records.len()).map(|i| vec![i]).collect();

    loop {
        let mut best_pair: Option<(usize, usize, f32)> = None;
        for i in 0..clusters.len() {
            for j in (i + 1)..clusters.len() {
                if clusters[i].len() + clusters[j].len() > 4 {
                    continue;
                }
                // Check all-pairs floor to prevent chaining drift.
                let mut min_pair = f32::INFINITY;
                let mut sum_pair = 0.0_f32;
                let mut count = 0usize;
                for &ai in &clusters[i] {
                    for &bi in &clusters[j] {
                        let s = sim_between(records[ai], records[bi]);
                        min_pair = min_pair.min(s);
                        sum_pair += s;
                        count += 1;
                    }
                }
                let avg = if count > 0 {
                    sum_pair / count as f32
                } else {
                    0.0
                };
                if avg >= min_sim
                    && min_pair >= floor_sim
                    && best_pair.is_none_or(|(_, _, best_s)| avg > best_s)
                {
                    best_pair = Some((i, j, avg));
                }
            }
        }
        let Some((i, j, _)) = best_pair else {
            break;
        };
        let merged = clusters.remove(j);
        clusters[i].extend(merged);
    }

    let mut out = Vec::with_capacity(clusters.len());
    for cluster in clusters {
        if cluster.len() == 1 {
            let rec = records[cluster[0]];
            out.push(format_single_profile_line(rec));
            continue;
        }
        // Select medoid with highest average similarity to cluster peers (tie-break by record ID).
        let mut medoid_pos = 0usize;
        let mut best_avg = f32::NEG_INFINITY;
        for (pos, &idx_i) in cluster.iter().enumerate() {
            let avg = cluster
                .iter()
                .filter(|&&idx_j| idx_j != idx_i)
                .map(|&idx_j| sim_between(records[idx_i], records[idx_j]))
                .sum::<f32>()
                / ((cluster.len() - 1) as f32);
            if avg > best_avg
                || ((avg - best_avg).abs() < 1e-6
                    && records[idx_i].id < records[cluster[medoid_pos]].id)
            {
                best_avg = avg;
                medoid_pos = pos;
            }
        }
        let lead = records[cluster[medoid_pos]];
        let mut combined = format_single_profile_line(lead);
        for (pos, &idx_i) in cluster.iter().enumerate() {
            if pos == medoid_pos {
                continue;
            }
            let peer = records[idx_i];
            if token_jaccard(&lead.content, &peer.content) < 0.78 {
                combined.push_str("; ");
                combined.push_str(char_prefix(&peer.content, 80));
            }
        }
        out.push(combined);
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

fn compute_profile_fingerprint(
    soul: Option<(u64, &str)>,
    records: &[MemoryRecord],
    memos: &[crate::model::MemoItem],
    budget: usize,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(budget.to_le_bytes());
    if let Some((rev, content)) = soul {
        hasher.update(rev.to_le_bytes());
        hasher.update(content.as_bytes());
    }
    for r in records {
        hasher.update(r.id.as_bytes());
        hasher.update(r.content.as_bytes());
        hasher.update(r.domain.as_str().as_bytes());
        hasher.update([r.importance]);
        if let Some(ref k) = r.memory_key {
            hasher.update(k.as_bytes());
        }
    }
    for m in memos {
        hasher.update(m.id.as_bytes());
        hasher.update(m.title.as_bytes());
        hasher.update(m.status.as_str().as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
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
        db.upsert_memory(UpsertMemoryInput {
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
        db.upsert_memo(
            OWNER_NAMESPACE,
            None,
            "周五续费云主机",
            "",
            9,
            Some("2026-12-11"),
            None,
        )
        .unwrap();

        let cache = MultiNamespaceIndexCache::default();
        let first = compile_resident_profile(&db, &cache, OWNER_NAMESPACE, &[], 2000).unwrap();
        assert!(first.prompt_text.contains("### Soul"));
        assert!(first.prompt_text.contains("### Core Constraints & Safety"));
        assert!(first.prompt_text.contains("花生"));
        assert!(first.prompt_text.contains("### Active Memos"));
        assert!(first.prompt_text.contains("### Queryable Catalog"));

        // Access reinforcement updates `last_accessed_at` / `access_count`, but must NOT perturb
        // the Prefix Cache fingerprint.
        db.record_access_reinforcement(&[allergy.id], true).unwrap();
        cache.invalidate(OWNER_NAMESPACE);
        let second = compile_resident_profile(&db, &cache, OWNER_NAMESPACE, &[], 2000).unwrap();
        assert_eq!(first.fingerprint, second.fingerprint);
        assert_eq!(first.prompt_text, second.prompt_text);
    }
}
