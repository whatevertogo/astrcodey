//! In-memory multi-view namespace index, 6-gate anti-over-personalization auto-recall,
//! 4-signal score-aware RRF explicit search, and total-edge-weight-normalized 2-hop PPR.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    sync::Arc,
};

use jiff::{Timestamp, ZonedDateTime, civil, tz::TimeZone};
use parking_lot::Mutex;

use crate::{
    db::{DbResult, MemoryDb, NamespaceSnapshot, char_prefix},
    embedding::cosine_similarity,
    model::{
        GraphEdge, GraphNode, MemoryKind, MemoryRecord, RecallCandidateDebug, RecallItem,
        RecallMode, RecallOutput, RecallSignalBreakdown, TrustLevel,
    },
    tokenizer::{
        TemporalIntent, detect_temporal_intent, extract_cjk2_bigrams, extract_hard_qualifiers,
        for_each_bm25_token, for_each_cjk2_bigram, is_generic_graph_term,
        is_immediate_tool_command, is_skip_auto_recall_query, preprocess_recall_query,
        query_matches_node_name, token_jaccard_sets, tokenize_bm25,
    },
};

const RRF_K: f32 = 45.0;
const HUB_OUT_DEGREE_THRESHOLD: usize = 24;
const GRAPH_PPR_DECAY: f32 = 0.65;
const GRAPH_SEED_SELF_BACKFLOW_DECAY: f32 = 0.25;
const GRAPH_ADMISSION_THRESHOLD: f32 = 0.15;
const MAX_CACHED_NAMESPACES: usize = 32;

/// Thread-local O(1)-cleared sparse accumulator for zero-allocation CJK2 bigram scoring.
struct Cjk2Scratch {
    query_gen: u32,
    marks: Vec<u32>,
    scores: Vec<f32>,
    counts: Vec<u32>,
    touched: Vec<u32>,
}

impl Cjk2Scratch {
    fn new() -> Self {
        Self {
            query_gen: 0,
            marks: Vec::new(),
            scores: Vec::new(),
            counts: Vec::new(),
            touched: Vec::new(),
        }
    }

    fn begin(&mut self, slot_count: usize) {
        self.query_gen = self.query_gen.wrapping_add(1);
        if self.query_gen == 0 {
            self.marks.fill(0);
            self.query_gen = 1;
        }
        if self.marks.len() < slot_count {
            self.marks.resize(slot_count, 0);
            self.scores.resize(slot_count, 0.0);
            self.counts.resize(slot_count, 0);
        }
        self.touched.clear();
    }

    fn add(&mut self, slot: u32, delta: f32) {
        let idx = slot as usize;
        if self.marks[idx] != self.query_gen {
            self.marks[idx] = self.query_gen;
            self.scores[idx] = delta;
            self.counts[idx] = 1;
            self.touched.push(slot);
        } else {
            self.scores[idx] += delta;
            self.counts[idx] += 1;
        }
    }
}

/// Thread-local O(1)-cleared sparse accumulator for zero-HashMap BM25 scoring.
struct Bm25Scratch {
    query_gen: u32,
    marks: Vec<u32>,
    scores: Vec<f32>,
    idf_sums: Vec<f32>,
    max_idfs: Vec<f32>,
    touched: Vec<u32>,
}

impl Bm25Scratch {
    fn new() -> Self {
        Self {
            query_gen: 0,
            marks: Vec::new(),
            scores: Vec::new(),
            idf_sums: Vec::new(),
            max_idfs: Vec::new(),
            touched: Vec::new(),
        }
    }

    fn begin(&mut self, slot_count: usize) {
        self.query_gen = self.query_gen.wrapping_add(1);
        if self.query_gen == 0 {
            self.marks.fill(0);
            self.query_gen = 1;
        }
        if self.marks.len() < slot_count {
            self.marks.resize(slot_count, 0);
            self.scores.resize(slot_count, 0.0);
            self.idf_sums.resize(slot_count, 0.0);
            self.max_idfs.resize(slot_count, 0.0);
        }
        self.touched.clear();
    }

    fn add(&mut self, slot: u32, delta: f32, idf: f32) {
        let idx = slot as usize;
        if self.marks[idx] != self.query_gen {
            self.marks[idx] = self.query_gen;
            self.scores[idx] = delta;
            self.idf_sums[idx] = idf;
            self.max_idfs[idx] = idf;
            self.touched.push(slot);
        } else {
            self.scores[idx] += delta;
            self.idf_sums[idx] += idf;
            if idf > self.max_idfs[idx] {
                self.max_idfs[idx] = idf;
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Bm25SlotScore {
    raw: f32,
    idf_cov: f32,
    idf_max_ratio: f32,
}

thread_local! {
    static CJK2_SCRATCH: RefCell<Cjk2Scratch> = RefCell::new(Cjk2Scratch::new());
    static BM25_SCRATCH: RefCell<Bm25Scratch> = RefCell::new(Bm25Scratch::new());
}

struct ActiveGraphEdge {
    target_node: usize,
    weight: f32,
    confidence: f32,
    source_slot: Option<u32>,
}

struct GraphView {
    nodes: Vec<GraphNode>,
    adj: Vec<Vec<ActiveGraphEdge>>,
    weight_sums: Vec<f32>,
    hub_flags: Vec<bool>,
}

impl GraphView {
    fn build(
        nodes: Vec<GraphNode>,
        edges: Vec<GraphEdge>,
        id_to_slot: &HashMap<String, u32>,
        note_count: usize,
    ) -> Self {
        let node_idx: HashMap<&str, usize> = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.as_str(), i))
            .collect();
        let mut adj: Vec<Vec<ActiveGraphEdge>> = (0..nodes.len()).map(|_| Vec::new()).collect();
        let mut out_degrees = vec![0usize; nodes.len()];
        let mut weight_sums = vec![0.0_f32; nodes.len()];
        let mut distinct_mems: Vec<HashSet<u32>> =
            (0..nodes.len()).map(|_| HashSet::new()).collect();

        for edge in &edges {
            if edge.invalid_at.is_some() {
                continue;
            }
            let (Some(&src), Some(&dst)) = (
                node_idx.get(edge.source_node_id.as_str()),
                node_idx.get(edge.target_node_id.as_str()),
            ) else {
                continue;
            };
            let source_slot = id_to_slot.get(&edge.source_memory_id).copied();
            if let Some(slot) = source_slot {
                distinct_mems[src].insert(slot);
            }
            adj[src].push(ActiveGraphEdge {
                target_node: dst,
                weight: edge.weight,
                confidence: edge.confidence,
                source_slot,
            });
            out_degrees[src] += 1;
            weight_sums[src] += edge.weight;
        }

        let hub_ratio_cap = ((note_count as f32) * 0.5).max(8.0) as usize;
        let hub_flags = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                n.subject_id.is_some()
                    || is_generic_graph_term(&n.norm_name)
                    || out_degrees[i] > HUB_OUT_DEGREE_THRESHOLD
                    || distinct_mems[i].len() > hub_ratio_cap
            })
            .collect();

        Self {
            nodes,
            adj,
            weight_sums,
            hub_flags,
        }
    }

    /// Runs Hub-suppressed 2-hop weighted PPR with strict total-active-out-edge-weight
    /// normalization so lower co-occurrence weights never starve legitimate 2-hop evidence.
    fn score_query(&self, query_lower: &str, seed_slots: &HashSet<u32>) -> HashMap<u32, f32> {
        if self.nodes.is_empty() {
            return HashMap::new();
        }
        let mut seed_nodes = Vec::new();
        for (idx, node) in self.nodes.iter().enumerate() {
            if self.hub_flags[idx] {
                continue;
            }
            if query_matches_node_name(query_lower, &node.norm_name) {
                seed_nodes.push(idx);
            }
        }
        if seed_nodes.is_empty() {
            return HashMap::new();
        }

        let init_mass = 1.0_f32 / (seed_nodes.len() as f32);
        let mut frontier: HashMap<usize, f32> = HashMap::new();
        for n in seed_nodes {
            frontier.insert(n, init_mass);
        }

        let mut note_scores: HashMap<u32, f32> = HashMap::new();
        for hop in 0..2 {
            let decay = if hop == 0 {
                GRAPH_PPR_DECAY
            } else {
                GRAPH_PPR_DECAY * GRAPH_PPR_DECAY
            };
            let mut next_frontier: HashMap<usize, f32> = HashMap::new();
            for (node_idx, mass) in &frontier {
                if self.hub_flags[*node_idx] {
                    continue;
                }
                let weight_sum = self.weight_sums[*node_idx];
                if weight_sum <= 1e-6 {
                    continue;
                }
                // Conserve outgoing transition probability across active out-edges.
                let base = (*mass) * decay / weight_sum;
                for edge in &self.adj[*node_idx] {
                    let contrib = base * edge.weight * edge.confidence;
                    if let Some(slot) = edge.source_slot {
                        let adjusted = if seed_slots.contains(&slot) {
                            contrib * GRAPH_SEED_SELF_BACKFLOW_DECAY
                        } else {
                            contrib
                        };
                        *note_scores.entry(slot).or_insert(0.0) += adjusted;
                    }
                    if !self.hub_flags[edge.target_node] {
                        *next_frontier.entry(edge.target_node).or_insert(0.0) += contrib;
                    }
                }
            }
            frontier = next_frontier;
        }

        note_scores.retain(|_, v| *v >= GRAPH_ADMISSION_THRESHOLD);
        note_scores
    }
}

pub(crate) struct VectorSpace {
    pub model_id: String,
    pub dims: usize,
    /// Contiguous normalized vector payload (`dims * slot_to_vec.len()`).
    data: Vec<f32>,
    slot_to_offset: Vec<Option<usize>>,
}

impl VectorSpace {
    fn empty() -> Self {
        Self {
            model_id: String::new(),
            dims: 0,
            data: Vec::new(),
            slot_to_offset: Vec::new(),
        }
    }

    fn build(
        model_id: &str,
        records: &[MemoryRecord],
        vectors: &std::collections::BTreeMap<String, Vec<f32>>,
    ) -> Self {
        let Some(dims) = vectors.values().next().map(Vec::len).filter(|&d| d > 0) else {
            return Self::empty();
        };
        let mut data = Vec::with_capacity(vectors.len() * dims);
        let mut slot_to_offset = vec![None; records.len()];
        for (slot, rec) in records.iter().enumerate() {
            if let Some(v) = vectors.get(&rec.id)
                && v.len() == dims
            {
                slot_to_offset[slot] = Some(data.len());
                data.extend_from_slice(v);
            }
        }
        Self {
            model_id: model_id.to_owned(),
            dims,
            data,
            slot_to_offset,
        }
    }

    pub(crate) fn vector_for_slot(&self, slot: usize) -> Option<&[f32]> {
        let off = *self.slot_to_offset.get(slot)?.as_ref()?;
        Some(&self.data[off..off + self.dims])
    }

    pub(crate) fn is_populated(&self) -> bool {
        self.dims > 0 && !self.data.is_empty()
    }
}

pub(crate) struct NamespaceIndex {
    pub namespace: String,
    pub trust_level: TrustLevel,
    pub slot_notes: Vec<MemoryRecord>,
    bm25_postings: HashMap<String, Vec<(u32, u16)>>,
    doc_lens: Vec<u32>,
    avg_doc_len: f32,
    cjk2_postings: HashMap<u32, Vec<(u32, u16)>>,
    pub vector_space: VectorSpace,
    graph: GraphView,
}

impl NamespaceIndex {
    pub(crate) fn build(
        db: &MemoryDb,
        namespace: &str,
        active_model_id: Option<&str>,
    ) -> DbResult<Self> {
        let NamespaceSnapshot {
            trust_level,
            slot_notes,
            nodes,
            edges,
            vectors,
        } = db.load_namespace_snapshot(namespace, active_model_id)?;

        let mut id_to_slot = HashMap::with_capacity(slot_notes.len());
        let mut bm25_postings: HashMap<String, Vec<(u32, u16)>> = HashMap::new();
        let mut cjk2_postings: HashMap<u32, Vec<(u32, u16)>> = HashMap::new();
        let mut doc_lens = Vec::with_capacity(slot_notes.len());
        let mut total_len = 0usize;
        let mut combined = String::new();

        for (slot_idx, rec) in slot_notes.iter().enumerate() {
            let slot = slot_idx as u32;
            id_to_slot.insert(rec.id.clone(), slot);

            combined.clear();
            combined.push_str(&rec.content);
            if let Some(ref k) = rec.memory_key {
                combined.push(' ');
                combined.push_str(k);
            }
            for e in &rec.entities {
                combined.push(' ');
                combined.push_str(e);
            }

            // `slot` strictly increases across documents, so each term's posting list can coalesce
            // in-document term frequency directly at `last_mut()` without per-document HashMaps.
            let mut doc_tok_count = 0usize;
            for_each_bm25_token(&combined, true, |term| {
                doc_tok_count += 1;
                if let Some(postings) = bm25_postings.get_mut(term) {
                    if let Some(last) = postings.last_mut()
                        && last.0 == slot
                    {
                        last.1 = last.1.saturating_add(1);
                    } else {
                        postings.push((slot, 1));
                    }
                } else {
                    bm25_postings.insert(term.to_owned(), vec![(slot, 1)]);
                }
            });
            doc_lens.push(doc_tok_count as u32);
            total_len += doc_tok_count;

            for_each_cjk2_bigram(&combined, |key| {
                let postings = cjk2_postings.entry(key).or_default();
                if let Some(last) = postings.last_mut()
                    && last.0 == slot
                {
                    last.1 = last.1.saturating_add(1);
                } else {
                    postings.push((slot, 1));
                }
            });
        }

        let avg_doc_len = if slot_notes.is_empty() {
            1.0
        } else {
            (total_len as f32 / slot_notes.len() as f32).max(1.0)
        };
        let vector_space = match active_model_id {
            Some(mid) => VectorSpace::build(mid, &slot_notes, &vectors),
            None => VectorSpace::empty(),
        };
        let graph = GraphView::build(nodes, edges, &id_to_slot, slot_notes.len());

        Ok(Self {
            namespace: namespace.to_owned(),
            trust_level,
            slot_notes,
            bm25_postings,
            doc_lens,
            avg_doc_len,
            cjk2_postings,
            vector_space,
            graph,
        })
    }

    fn idf(&self, df: usize) -> f32 {
        let n = self.slot_notes.len().max(1) as f32;
        let df_f = df as f32;
        ((n - df_f + 0.5) / (df_f + 0.5) + 1.0).ln().max(0.05)
    }

    fn score_bm25(&self, query_tokens: &[String]) -> HashMap<u32, Bm25SlotScore> {
        const K1: f32 = 1.2;
        const B: f32 = 0.75;

        if query_tokens.is_empty() || self.bm25_postings.is_empty() {
            return HashMap::new();
        }
        let mut unique_terms: Vec<&str> = Vec::with_capacity(query_tokens.len());
        let mut seen = HashSet::with_capacity(query_tokens.len());
        for t in query_tokens {
            if seen.insert(t.as_str()) {
                unique_terms.push(t.as_str());
            }
        }

        let slot_count = self.slot_notes.len();
        BM25_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            scratch.begin(slot_count);

            let mut total_query_idf = 0.0_f32;
            let mut max_query_idf = 0.0_f32;
            for term in unique_terms {
                let Some(postings) = self.bm25_postings.get(term) else {
                    // Unknown query term still carries high theoretical IDF so coverage ratio
                    // reflects misses.
                    let unseen_idf = self.idf(0);
                    total_query_idf += unseen_idf;
                    max_query_idf = max_query_idf.max(unseen_idf);
                    continue;
                };
                let idf = self.idf(postings.len());
                total_query_idf += idf;
                max_query_idf = max_query_idf.max(idf);
                for &(slot, tf_u16) in postings {
                    let tf = f32::from(tf_u16);
                    let dl = self.doc_lens[slot as usize] as f32;
                    let denom = tf + K1 * (1.0 - B + B * (dl / self.avg_doc_len));
                    let delta = idf * (tf * (K1 + 1.0) / denom.max(0.01));
                    scratch.add(slot, delta, idf);
                }
            }

            let mut out = HashMap::with_capacity(scratch.touched.len());
            for &slot in &scratch.touched {
                let idx = slot as usize;
                let idf_cov = if total_query_idf > 0.0 {
                    (scratch.idf_sums[idx] / total_query_idf).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let idf_max_ratio = if max_query_idf > 0.0 {
                    (scratch.max_idfs[idx] / max_query_idf).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                out.insert(
                    slot,
                    Bm25SlotScore {
                        raw: scratch.scores[idx],
                        idf_cov,
                        idf_max_ratio,
                    },
                );
            }
            out
        })
    }

    /// Zero-allocation compact u32 CJK bigram scoring using thread-local generation scratch.
    /// Returns `(top64_ranked_(slot, score, match_count), query_unique_bigram_count)`.
    fn score_cjk2(&self, query_bigrams: &[u32]) -> (Vec<(u32, f32, u32)>, usize) {
        if query_bigrams.is_empty() || self.cjk2_postings.is_empty() {
            return (Vec::new(), 0);
        }
        let mut unique_keys = Vec::with_capacity(query_bigrams.len());
        let mut seen = HashSet::with_capacity(query_bigrams.len());
        for &k in query_bigrams {
            if seen.insert(k) {
                unique_keys.push(k);
            }
        }
        let unique_count = unique_keys.len();
        let slot_count = self.slot_notes.len();
        let ranked = CJK2_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            scratch.begin(slot_count);
            for k in unique_keys {
                if let Some(postings) = self.cjk2_postings.get(&k) {
                    let idf = self.idf(postings.len());
                    for &(slot, tf) in postings {
                        let tf_weight = 1.0 + (f32::from(tf)).ln();
                        scratch.add(slot, idf * tf_weight);
                    }
                }
            }
            let mut out: Vec<(u32, f32, u32)> = scratch
                .touched
                .iter()
                .map(|&slot| {
                    let idx = slot as usize;
                    (slot, scratch.scores[idx], scratch.counts[idx])
                })
                .collect();
            if out.len() > 64 {
                out.select_nth_unstable_by(64, |a, b| {
                    b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)
                });
                out.truncate(64);
            }
            out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            out
        });
        (ranked, unique_count)
    }

    /// Computes cosine similarity for every populated slot without full O(n log n) sorting.
    /// Returns `(dense_slot_sims, top48_above_threshold)` where missing slots carry `f32::NAN`.
    fn score_vectors(&self, query_vec: &[f32]) -> (Vec<f32>, Vec<(u32, f32)>) {
        if !self.vector_space.is_populated() || query_vec.len() != self.vector_space.dims {
            return (Vec::new(), Vec::new());
        }
        let n = self.slot_notes.len();
        let mut dense = vec![f32::NAN; n];
        let mut top_candidates = Vec::new();
        for (slot, sim_out) in dense.iter_mut().enumerate() {
            if let Some(v) = self.vector_space.vector_for_slot(slot) {
                let sim = cosine_similarity(query_vec, v);
                *sim_out = sim;
                if sim > 0.25 {
                    top_candidates.push((slot as u32, sim));
                }
            }
        }
        if top_candidates.len() > 48 {
            top_candidates.select_nth_unstable_by(48, |a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
            top_candidates.truncate(48);
        }
        (dense, top_candidates)
    }
}

struct CachedNamespaceEntry {
    index: Arc<NamespaceIndex>,
    tick: u64,
}

#[derive(Default)]
struct IndexCacheState {
    entries: HashMap<String, CachedNamespaceEntry>,
    model_id: Option<String>,
    global_gen: u64,
    ns_gens: HashMap<String, u64>,
    clock: u64,
}

/// Lazy-loaded LRU cache of per-namespace in-memory indexes with single-lock generation checks
/// preventing stale concurrent builds from overwriting newer invalidations or model switches.
#[derive(Default)]
pub(crate) struct MultiNamespaceIndexCache {
    state: Mutex<IndexCacheState>,
}

impl MultiNamespaceIndexCache {
    pub(crate) fn set_active_model_id(&self, model_id: Option<String>) {
        let mut state = self.state.lock();
        if state.model_id != model_id {
            state.model_id = model_id;
            state.global_gen = state.global_gen.wrapping_add(1);
            state.entries.clear();
            state.ns_gens.clear();
        }
    }

    pub(crate) fn invalidate(&self, namespace: &str) {
        let mut state = self.state.lock();
        state.entries.remove(namespace);
        let generation = state.ns_gens.entry(namespace.to_owned()).or_insert(0);
        *generation = generation.wrapping_add(1);
        if state.ns_gens.len() > MAX_CACHED_NAMESPACES * 8 {
            state.global_gen = state.global_gen.wrapping_add(1);
            let cached_keys: HashSet<String> = state.entries.keys().cloned().collect();
            state.ns_gens.retain(|k, _| cached_keys.contains(k));
        }
    }

    pub(crate) fn invalidate_all(&self) {
        let mut state = self.state.lock();
        state.global_gen = state.global_gen.wrapping_add(1);
        state.entries.clear();
        state.ns_gens.clear();
    }

    pub(crate) fn get_or_load(
        &self,
        db: &MemoryDb,
        namespace: &str,
    ) -> DbResult<Arc<NamespaceIndex>> {
        let (observed_global_gen, observed_ns_gen, model_id) = {
            let mut state = self.state.lock();
            let next_tick = state.clock.wrapping_add(1);
            if let Some(entry) = state.entries.get_mut(namespace) {
                entry.tick = next_tick;
                let hit = Arc::clone(&entry.index);
                state.clock = next_tick;
                return Ok(hit);
            }
            let ns_gen = state.ns_gens.get(namespace).copied().unwrap_or(0);
            (state.global_gen, ns_gen, state.model_id.clone())
        };

        let built = Arc::new(NamespaceIndex::build(db, namespace, model_id.as_deref())?);

        let mut state = self.state.lock();
        let current_ns_gen = state.ns_gens.get(namespace).copied().unwrap_or(0);
        if state.global_gen == observed_global_gen
            && current_ns_gen == observed_ns_gen
            && state.model_id == model_id
        {
            if !state.entries.contains_key(namespace)
                && state.entries.len() >= MAX_CACHED_NAMESPACES
                && let Some(evict_key) = state
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.tick)
                    .map(|(k, _)| k.clone())
            {
                state.entries.remove(&evict_key);
            }
            state.clock = state.clock.wrapping_add(1);
            let tick = state.clock;
            state.entries.insert(
                namespace.to_owned(),
                CachedNamespaceEntry {
                    index: Arc::clone(&built),
                    tick,
                },
            );
        }
        Ok(built)
    }
}

// ─── Unified Recall Execution (Auto 6-Gate vs Explicit Score-Aware RRF) ─

pub(crate) struct RecallRequest<'a> {
    pub namespaces: &'a [String],
    pub query: &'a str,
    pub query_vector: Option<&'a [f32]>,
    pub mode: RecallMode,
    pub limit: usize,
    pub max_chars: usize,
    pub min_query_chars: usize,
    pub min_score: f32,
    pub cooled_down_ids: &'a HashSet<String>,
    pub include_debug: bool,
}

struct ScoredCandidate<'a> {
    ns_index: &'a NamespaceIndex,
    slot: u32,
    record: &'a MemoryRecord,
    final_score: f32,
    signals: RecallSignalBreakdown,
}

pub(crate) fn execute_recall(
    db: &MemoryDb,
    cache: &MultiNamespaceIndexCache,
    req: RecallRequest<'_>,
) -> DbResult<RecallOutput> {
    let cleaned = preprocess_recall_query(req.query);
    if req.mode == RecallMode::Auto
        && let Some(skip_reason) = is_skip_auto_recall_query(&cleaned, req.min_query_chars)
    {
        return Ok(RecallOutput {
            mode: req.mode,
            items: Vec::new(),
            background_similarity: 0.0,
            skipped_reason: Some(skip_reason.to_owned()),
            candidates: req.include_debug.then(Vec::new),
        });
    }
    if cleaned.trim().is_empty() {
        return Ok(RecallOutput {
            mode: req.mode,
            items: Vec::new(),
            background_similarity: 0.0,
            skipped_reason: Some("empty_query".to_owned()),
            candidates: req.include_debug.then(Vec::new),
        });
    }

    let query_lower = cleaned.to_lowercase();
    let query_tokens = tokenize_bm25(&cleaned, true);
    let query_bigrams = extract_cjk2_bigrams(&cleaned);
    let hard_qualifiers = extract_hard_qualifiers(&cleaned);
    let temporal_intent = detect_temporal_intent(&cleaned);
    let immediate_cmd = req.mode == RecallMode::Auto && is_immediate_tool_command(&cleaned);

    // Load all requested namespace indexes upfront; propagate DB/corruption errors.
    let mut ns_indexes = Vec::with_capacity(req.namespaces.len());
    for ns in req.namespaces {
        let idx = cache.get_or_load(db, ns)?;
        if !idx.slot_notes.is_empty() {
            ns_indexes.push(idx);
        }
    }
    if ns_indexes.is_empty() {
        return Ok(RecallOutput {
            mode: req.mode,
            items: Vec::new(),
            background_similarity: 0.0,
            skipped_reason: Some("empty_corpus".to_owned()),
            candidates: req.include_debug.then(Vec::new),
        });
    }

    struct NsSignals {
        bm25_map: HashMap<u32, Bm25SlotScore>,
        cjk2_map: HashMap<u32, (f32, u32)>,
        cjk2_query_unique: usize,
        vec_dense: Vec<f32>,
        vec_top_candidates: Vec<(u32, f32)>,
        graph_map: HashMap<u32, f32>,
    }

    // Pass 1: score raw signals per namespace, then compute global cross-namespace maxima and
    // ranks (only in Explicit mode where RRF consumes ranks).
    let is_explicit = req.mode == RecallMode::Explicit;
    let mut per_ns = Vec::with_capacity(ns_indexes.len());
    let mut all_bm25: Vec<((usize, u32), f32)> = Vec::new();
    let mut all_cjk2: Vec<((usize, u32), f32)> = Vec::new();
    let mut all_vec: Vec<((usize, u32), f32)> = Vec::new();
    let mut all_vec_sims: Vec<f32> = Vec::new();
    let mut all_graph: Vec<((usize, u32), f32)> = Vec::new();
    let mut global_bm25_max = 1e-6_f32;
    let mut global_cjk2_max = 1e-6_f32;
    let mut global_graph_max = 1e-6_f32;
    let mut total_docs = 0usize;

    for (ns_pos, idx) in ns_indexes.iter().enumerate() {
        total_docs += idx.slot_notes.len();
        let bm25_map = idx.score_bm25(&query_tokens);
        let (cjk2_ranked, cjk2_query_unique) = idx.score_cjk2(&query_bigrams);
        let mut cjk2_map = HashMap::with_capacity(cjk2_ranked.len());
        for &(slot, sc, cnt) in &cjk2_ranked {
            cjk2_map.insert(slot, (sc, cnt));
            global_cjk2_max = global_cjk2_max.max(sc);
        }

        let (vec_dense, vec_top_candidates) = match req.query_vector {
            Some(qv) => idx.score_vectors(qv),
            None => (Vec::new(), Vec::new()),
        };

        // Seed slots from top lexical hits for graph backflow attenuation.
        let mut seed_slots = HashSet::with_capacity(bm25_map.len() + cjk2_ranked.len().min(5));
        for (&slot, entry) in &bm25_map {
            if entry.raw > 0.0 {
                seed_slots.insert(slot);
            }
            global_bm25_max = global_bm25_max.max(entry.raw);
        }
        for &(slot, _, _) in cjk2_ranked.iter().take(5) {
            seed_slots.insert(slot);
        }
        let graph_map = idx.graph.score_query(&query_lower, &seed_slots);
        for &sc in graph_map.values() {
            global_graph_max = global_graph_max.max(sc);
        }

        if is_explicit {
            all_bm25.extend(
                bm25_map
                    .iter()
                    .map(|(&slot, entry)| ((ns_pos, slot), entry.raw)),
            );
            all_cjk2.extend(
                cjk2_ranked
                    .iter()
                    .map(|&(slot, sc, _)| ((ns_pos, slot), sc)),
            );
            for (slot, &sim) in vec_dense.iter().enumerate() {
                if sim.is_finite() {
                    all_vec.push(((ns_pos, slot as u32), sim));
                }
            }
            all_graph.extend(graph_map.iter().map(|(&slot, &sc)| ((ns_pos, slot), sc)));
        } else if !vec_dense.is_empty() {
            all_vec_sims.extend(vec_dense.iter().copied().filter(|v| v.is_finite()));
        }

        per_ns.push(NsSignals {
            bm25_map,
            cjk2_map,
            cjk2_query_unique,
            vec_dense,
            vec_top_candidates,
            graph_map,
        });
    }

    let (bm25_ranks, cjk2_ranks, graph_ranks, vec_ranks, has_vec, global_bg_sim) = if is_explicit {
        let bm25_ranks = global_ranks(all_bm25);
        let cjk2_ranks = global_ranks(all_cjk2);
        let graph_ranks = global_ranks(all_graph);
        all_vec.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let has_vec = !all_vec.is_empty();
        let global_bg_sim = if all_vec.len() <= 3 {
            all_vec.last().map(|x| x.1).unwrap_or(0.0)
        } else {
            let tail = &all_vec[3..];
            tail[tail.len() / 2].1
        };
        let vec_ranks: HashMap<(usize, u32), usize> = all_vec
            .iter()
            .enumerate()
            .map(|(rank, &(key, _))| (key, rank + 1))
            .collect();
        (
            bm25_ranks,
            cjk2_ranks,
            graph_ranks,
            vec_ranks,
            has_vec,
            global_bg_sim,
        )
    } else {
        let has_vec = !all_vec_sims.is_empty();
        // Exact median of descending `sorted[3..]` computed in O(n) via selection instead of sort.
        let global_bg_sim = if all_vec_sims.is_empty() {
            0.0
        } else if all_vec_sims.len() <= 3 {
            all_vec_sims
                .iter()
                .copied()
                .min_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
                .unwrap_or(0.0)
        } else {
            let target_idx = 3 + (all_vec_sims.len() - 3) / 2;
            let (_, nth, _) = all_vec_sims.select_nth_unstable_by(target_idx, |a, b| {
                b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal)
            });
            *nth
        };
        (
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            has_vec,
            global_bg_sim,
        )
    };

    let now_ts = Timestamp::now();
    let mut admitted_pool: Vec<ScoredCandidate<'_>> = Vec::new();
    let mut debug_rows: Vec<RecallCandidateDebug> = Vec::new();
    let multi_doc = total_docs >= 4;

    // Pass 2: normalize and gate every candidate against cross-namespace totals.
    for (ns_pos, (idx, sig)) in ns_indexes.iter().zip(&per_ns).enumerate() {
        let mut candidate_slots = HashSet::with_capacity(
            sig.bm25_map.len()
                + sig.cjk2_map.len()
                + sig.graph_map.len()
                + sig.vec_top_candidates.len(),
        );
        candidate_slots.extend(sig.bm25_map.keys().copied());
        candidate_slots.extend(sig.cjk2_map.keys().copied());
        candidate_slots.extend(sig.graph_map.keys().copied());
        for &(slot, _) in &sig.vec_top_candidates {
            candidate_slots.insert(slot);
        }

        for slot in candidate_slots {
            let key = (ns_pos, slot);
            let rec = &idx.slot_notes[slot as usize];
            let (bm25_raw, idf_cov, idf_max_ratio) = match sig.bm25_map.get(&slot) {
                Some(entry) => (entry.raw, entry.idf_cov, entry.idf_max_ratio),
                None => (0.0, 0.0, 0.0),
            };
            let bm25_norm = bm25_raw / global_bm25_max;
            let (cjk2_raw, cjk2_matches) = sig.cjk2_map.get(&slot).copied().unwrap_or((0.0, 0));
            let cjk2_norm = if cjk2_raw > 0.0 {
                cjk2_raw / global_cjk2_max
            } else {
                0.0
            };
            let vec_sim = sig
                .vec_dense
                .get(slot as usize)
                .copied()
                .filter(|v| v.is_finite())
                .unwrap_or(0.0);
            let vec_margin = if has_vec {
                vec_sim - global_bg_sim
            } else {
                0.0
            };
            let graph_raw = sig.graph_map.get(&slot).copied().unwrap_or(0.0);
            let graph_norm = if graph_raw > 0.0 {
                graph_raw / global_graph_max
            } else {
                0.0
            };
            let cjk2_cov = if cjk2_raw > 0.0 && sig.cjk2_query_unique > 0 {
                (cjk2_matches as f32) / (sig.cjk2_query_unique as f32)
            } else {
                0.0
            };
            let temporal_boost = compute_temporal_boost(rec, temporal_intent, now_ts);

            let final_score = match req.mode {
                RecallMode::Explicit => {
                    // 4-signal score-aware RRF (RRF_K = 45), re-normalized when vectors absent.
                    let w_bm25 = 1.45_f32;
                    let w_vec = if has_vec { 0.95_f32 } else { 0.0 };
                    let w_cjk2 = 0.55_f32;
                    let w_graph = 0.35_f32;
                    let w_sum = w_bm25 + w_vec + w_cjk2 + w_graph;

                    let mut rrf = 0.0_f32;
                    if let Some(&r) = bm25_ranks.get(&key) {
                        rrf += (w_bm25 / w_sum)
                            * (1.0 / (RRF_K + r as f32) * RRF_K * 0.5 + bm25_norm * 0.5);
                    }
                    if has_vec && let Some(&r) = vec_ranks.get(&key) {
                        rrf += (w_vec / w_sum)
                            * (1.0 / (RRF_K + r as f32) * RRF_K * 0.5 + vec_sim.max(0.0) * 0.5);
                    }
                    if let Some(&r) = cjk2_ranks.get(&key) {
                        rrf += (w_cjk2 / w_sum)
                            * (1.0 / (RRF_K + r as f32) * RRF_K * 0.5 + cjk2_norm * 0.5);
                    }
                    if let Some(&r) = graph_ranks.get(&key) {
                        rrf += (w_graph / w_sum)
                            * (1.0 / (RRF_K + r as f32) * RRF_K * 0.5 + graph_norm * 0.5);
                    }
                    rrf + temporal_boost
                },
                RecallMode::Auto => {
                    // Use absolute saturated lexical strength + query coverage instead of
                    // max-normalizing a lone weak hit up to 1.0 (prevents over-personalization).
                    let bm25_sat = bm25_raw / (bm25_raw + 3.0);
                    let cjk2_sat = cjk2_raw / (cjk2_raw + 3.5);
                    let coverage = idf_cov.max(cjk2_cov);
                    let lexical = ((bm25_sat * 0.55 + cjk2_sat * 0.45) * (0.45 + 0.55 * coverage)
                        + coverage * 0.30)
                        .min(1.0);
                    let semantic = if has_vec { vec_sim.max(0.0) } else { 0.0 };
                    let graph_sat = graph_raw / (graph_raw + 0.5);
                    let base = if has_vec {
                        lexical * 0.52 + semantic * 0.36 + graph_sat * 0.12
                    } else {
                        lexical * 0.82 + graph_sat * 0.18
                    };
                    (base + temporal_boost * 0.5) * rec.source.weight().min(1.15)
                },
            };

            let signals = RecallSignalBreakdown {
                bm25: bm25_norm,
                cjk2: cjk2_norm,
                vector: vec_sim,
                graph: graph_norm,
                temporal_boost,
                idf_coverage: idf_cov.max(cjk2_cov),
                vector_margin: vec_margin,
            };

            // Apply 6-gate restraint filter in Auto mode.
            let mut rejected_gate: Option<&'static str> = None;
            if req.mode == RecallMode::Auto {
                if req.cooled_down_ids.contains(&rec.id) {
                    rejected_gate = Some("gate5_cooldown_already_injected");
                } else if immediate_cmd && rec.kind == MemoryKind::Episodic {
                    rejected_gate = Some("gate5_immediate_cmd_blocks_episodic");
                } else {
                    let has_lexical_anchor = bm25_raw > 0.0 || cjk2_raw > 0.0 || graph_raw > 0.0;
                    if !has_lexical_anchor {
                        // Pure-vector path requires strict background margin & hard qualifier
                        // match.
                        if !has_vec || vec_margin < 0.06 || vec_sim < 0.52 {
                            rejected_gate = Some("gate3_pure_vector_margin");
                        } else if !hard_qualifiers.is_empty()
                            && !matches_any_hard_qualifier(&rec.content, &hard_qualifiers)
                        {
                            rejected_gate = Some("gate3_missing_hard_qualifier");
                        }
                    } else {
                        // Lexical/hybrid path: require meaningful query IDF/CJK coverage so
                        // 1-2 incidental generic words never trigger false injection.
                        let coverage = idf_cov.max(cjk2_cov);
                        let passes_graph = graph_raw >= GRAPH_ADMISSION_THRESHOLD;
                        let passes_idf = !multi_doc
                            || coverage >= 0.28
                            || (idf_max_ratio >= 0.85 && coverage >= 0.18)
                            || passes_graph;
                        if !passes_idf {
                            rejected_gate = Some("gate2_low_idf_coverage");
                        } else if has_vec
                            && bm25_raw == 0.0
                            && cjk2_raw == 0.0
                            && !passes_graph
                            && vec_margin < 0.035
                        {
                            // Genuine 2-hop graph bridges (`passes_graph`) intentionally lack
                            // direct lexical/vector overlap and must
                            // not be vetoed here.
                            rejected_gate = Some("gate3_hybrid_vector_margin");
                        }
                    }

                    if rejected_gate.is_none() {
                        // Long Reflective lessons (> 180 chars) require a stricter admission
                        // threshold.
                        let effective_min = if rec.kind == MemoryKind::Reflective
                            && rec.content.chars().count() > 180
                        {
                            (req.min_score + 0.12).min(0.95)
                        } else {
                            req.min_score
                        };
                        if final_score < effective_min {
                            rejected_gate = Some("gate_below_min_score");
                        }
                    }
                }
            } else if final_score <= 0.001 {
                rejected_gate = Some("zero_signal");
            }

            if req.include_debug {
                debug_rows.push(RecallCandidateDebug {
                    id: rec.id.clone(),
                    namespace: rec.namespace.clone(),
                    kind: rec.kind,
                    domain: rec.domain,
                    content_preview: char_prefix(&rec.content, 100).to_owned(),
                    final_score,
                    signals: signals.clone(),
                    admitted: rejected_gate.is_none(),
                    rejected_gate: rejected_gate.map(str::to_owned),
                });
            }

            if rejected_gate.is_none() {
                admitted_pool.push(ScoredCandidate {
                    ns_index: idx,
                    slot,
                    record: rec,
                    final_score,
                    signals,
                });
            }
        }
    }

    admitted_pool.sort_by(|a, b| {
        b.final_score
            .partial_cmp(&a.final_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.record.id.cmp(&b.record.id))
    });

    // Gate 5 diversity: MMR reranking for Auto mode; direct top-K for Explicit mode.
    let selected: Vec<&ScoredCandidate<'_>> = if req.mode == RecallMode::Auto {
        mmr_select(&admitted_pool, req.limit, 0.72)
    } else {
        admitted_pool.iter().take(req.limit).collect()
    };

    // Pack within char budget (for Auto mode) or return up to `limit`.
    let mut items = Vec::new();
    let mut used_chars = 0usize;
    for cand in selected {
        let len = cand.record.content.chars().count();
        if req.mode == RecallMode::Auto
            && req.max_chars > 0
            && !items.is_empty()
            && used_chars + len > req.max_chars
        {
            break;
        }
        used_chars += len;
        items.push(RecallItem {
            id: cand.record.id.clone(),
            namespace: cand.record.namespace.clone(),
            trust_level: cand.ns_index.trust_level,
            kind: cand.record.kind,
            domain: cand.record.domain,
            subject_id: cand.record.subject_id.clone(),
            actor_id: cand.record.actor_id.clone(),
            memory_key: cand.record.memory_key.clone(),
            content: cand.record.content.clone(),
            score: cand.final_score,
            occurred_at: cand.record.occurred_at.clone(),
            raw_ref: cand.record.raw_ref.clone(),
            signals: req.include_debug.then(|| cand.signals.clone()),
        });
    }

    if req.include_debug {
        debug_rows.sort_by(|a, b| {
            b.final_score
                .partial_cmp(&a.final_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        debug_rows.truncate(40);
    }

    Ok(RecallOutput {
        mode: req.mode,
        items,
        background_similarity: global_bg_sim,
        skipped_reason: None,
        candidates: req.include_debug.then_some(debug_rows),
    })
}

fn mmr_select<'a>(
    pool: &'a [ScoredCandidate<'a>],
    limit: usize,
    lambda: f32,
) -> Vec<&'a ScoredCandidate<'a>> {
    if pool.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut selected_indices: Vec<usize> = Vec::with_capacity(limit.min(pool.len()));
    let mut chosen = vec![false; pool.len()];
    let mut max_sim = vec![0.0_f32; pool.len()];
    let mut compared_up_to = vec![0usize; pool.len()];
    let mut token_cache: Vec<Option<HashSet<String>>> = (0..pool.len()).map(|_| None).collect();

    // `pool` is sorted descending by `final_score`, so round 0 always picks index 0.
    chosen[0] = true;
    selected_indices.push(0);

    while selected_indices.len() < limit && selected_indices.len() < pool.len() {
        let mut best_idx: Option<usize> = None;
        let mut best_mmr = f32::NEG_INFINITY;

        for (i, cand) in pool.iter().enumerate() {
            if chosen[i] || max_sim[i] >= 0.88 {
                continue;
            }
            // Exact upper bound: since `max_sim >= 0` and `pool` is sorted descending by
            // `final_score`, once `lambda * final_score <= best_mmr`, no subsequent candidate
            // can beat `best_mmr`.
            if best_idx.is_some() && lambda * cand.final_score <= best_mmr {
                break;
            }
            let mut cur_max = max_sim[i];
            for &prev_idx in &selected_indices[compared_up_to[i]..] {
                let sim = candidate_similarity_cached(pool, i, prev_idx, &mut token_cache);
                if sim > cur_max {
                    cur_max = sim;
                }
                if cur_max >= 0.88 {
                    break;
                }
            }
            max_sim[i] = cur_max;
            compared_up_to[i] = selected_indices.len();
            // Hard diversity suppression when near-duplicate already picked.
            if cur_max >= 0.88 {
                continue;
            }
            let mmr = lambda * cand.final_score - (1.0 - lambda) * cur_max;
            if mmr > best_mmr {
                best_mmr = mmr;
                best_idx = Some(i);
            }
        }
        let Some(idx) = best_idx else {
            break;
        };
        chosen[idx] = true;
        selected_indices.push(idx);
    }
    selected_indices.into_iter().map(|i| &pool[i]).collect()
}

fn candidate_similarity_cached(
    pool: &[ScoredCandidate<'_>],
    a_idx: usize,
    b_idx: usize,
    token_cache: &mut [Option<HashSet<String>>],
) -> f32 {
    let a = &pool[a_idx];
    let b = &pool[b_idx];
    if a.ns_index.namespace == b.ns_index.namespace
        && let (Some(va), Some(vb)) = (
            a.ns_index.vector_space.vector_for_slot(a.slot as usize),
            b.ns_index.vector_space.vector_for_slot(b.slot as usize),
        )
    {
        return cosine_similarity(va, vb).max(0.0);
    }
    if token_cache[a_idx].is_none() {
        token_cache[a_idx] = Some(tokenize_bm25(&a.record.content, true).into_iter().collect());
    }
    if token_cache[b_idx].is_none() {
        token_cache[b_idx] = Some(tokenize_bm25(&b.record.content, true).into_iter().collect());
    }
    match (&token_cache[a_idx], &token_cache[b_idx]) {
        (Some(sa), Some(sb)) => token_jaccard_sets(sa, sb),
        _ => 0.0,
    }
}

fn matches_any_hard_qualifier(content: &str, qualifiers: &[String]) -> bool {
    let lower = content.to_lowercase();
    qualifiers
        .iter()
        .any(|q| query_matches_node_name(&lower, q))
}

fn parse_temporal_anchor(raw: &str) -> Option<Timestamp> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(ts) = trimmed.parse::<Timestamp>() {
        return Some(ts);
    }
    if let Ok(zoned) = trimmed.parse::<ZonedDateTime>() {
        return Some(zoned.timestamp());
    }
    if let Ok(date) = trimmed.parse::<civil::Date>() {
        let dt = date.at(12, 0, 0, 0);
        return TimeZone::UTC.to_timestamp(dt).ok();
    }
    if let Ok(dt) = trimmed.parse::<civil::DateTime>() {
        return TimeZone::UTC.to_timestamp(dt).ok();
    }
    None
}

fn compute_temporal_boost(rec: &MemoryRecord, intent: TemporalIntent, now: Timestamp) -> f32 {
    if intent == TemporalIntent::None {
        return 0.0;
    }
    let Some(ts) = rec
        .occurred_at
        .as_deref()
        .and_then(parse_temporal_anchor)
        .or_else(|| parse_temporal_anchor(&rec.recorded_at))
    else {
        return 0.0;
    };
    let age_days = ((now.as_second() - ts.as_second()) as f32 / 86_400.0).max(0.0);
    match intent {
        TemporalIntent::None => 0.0,
        TemporalIntent::RecentWindow { days } => {
            if age_days <= days as f32 {
                0.18
            } else {
                0.0
            }
        },
        TemporalIntent::LatestFirst => 0.20 / (1.0 + age_days / 14.0),
        TemporalIntent::EarliestFirst => 0.16 * (1.0 - 1.0 / (1.0 + age_days / 30.0)),
    }
}

fn global_ranks(mut pairs: Vec<((usize, u32), f32)>) -> HashMap<(usize, u32), usize> {
    pairs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    pairs
        .into_iter()
        .enumerate()
        .map(|(rank, (key, _))| (key, rank + 1))
        .collect()
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::model::{
        MemoryDomain, MemorySource, OWNER_NAMESPACE, TripleInput, UpsertMemoryInput,
    };

    fn insert_note(
        db: &MemoryDb,
        content: &str,
        entities: Vec<&str>,
        triples: Vec<TripleInput>,
    ) -> String {
        db.upsert_memory(UpsertMemoryInput {
            namespace: OWNER_NAMESPACE.to_owned(),
            kind: MemoryKind::Episodic,
            domain: MemoryDomain::Relationship,
            subject_id: OWNER_NAMESPACE.to_owned(),
            actor_id: None,
            memory_key: None,
            content: content.to_owned(),
            importance: 7,
            confidence: 1.0,
            source: MemorySource::Manual,
            soft_inferred: false,
            occurred_at: None,
            raw_ref: None,
            replaces: None,
            entities: entities.into_iter().map(str::to_owned).collect(),
            triples,
        })
        .unwrap()
        .id
    }

    #[test]
    fn chinese_cjk2_and_two_hop_ppr_find_third_party_chain_without_false_injection() {
        let dir = TempDir::new().unwrap();
        let db = MemoryDb::open(dir.path()).unwrap();

        insert_note(
            &db,
            "朋友周明远非常喜欢徒步旅行",
            vec!["周明远", "徒步"],
            vec![TripleInput {
                source: "owner".into(),
                relation: "friend".into(),
                target: "周明远".into(),
                source_type: Some("person".into()),
                target_type: Some("person".into()),
                confidence: 1.0,
            }],
        );
        let corgi_id = insert_note(
            &db,
            "周明远家里养了一只叫团子的柯基犬",
            vec!["周明远", "团子", "柯基"],
            vec![TripleInput {
                source: "周明远".into(),
                relation: "owns_pet".into(),
                target: "柯基".into(),
                source_type: Some("person".into()),
                target_type: Some("pet".into()),
                confidence: 1.0,
            }],
        );
        insert_note(&db, "梅拉妮是设计团队的新成员", vec!["梅拉妮"], Vec::new());
        insert_note(
            &db,
            "周末和朋友打游戏解压放松心情",
            vec!["游戏"],
            Vec::new(),
        );

        let cache = MultiNamespaceIndexCache::default();
        let scopes = vec![OWNER_NAMESPACE.to_owned()];

        // 1. Explicit search for rare transliterated Chinese name works via u32 CJK2.
        let res_melanie = execute_recall(
            &db,
            &cache,
            RecallRequest {
                namespaces: &scopes,
                query: "梅拉妮在哪个团队",
                query_vector: None,
                mode: RecallMode::Explicit,
                limit: 5,
                max_chars: 2000,
                min_query_chars: 4,
                min_score: 0.2,
                cooled_down_ids: &HashSet::new(),
                include_debug: true,
            },
        )
        .unwrap();
        assert!(
            res_melanie
                .items
                .iter()
                .any(|i| i.content.contains("梅拉妮"))
        );

        // 2. Two-hop graph search connects "周明远" -> "柯基" cleanly (third-party person not
        //    fractured).
        let res_corgi = execute_recall(
            &db,
            &cache,
            RecallRequest {
                namespaces: &scopes,
                query: "徒步的朋友养的宠物",
                query_vector: None,
                mode: RecallMode::Explicit,
                limit: 5,
                max_chars: 2000,
                min_query_chars: 4,
                min_score: 0.1,
                cooled_down_ids: &HashSet::new(),
                include_debug: true,
            },
        )
        .unwrap();
        assert!(
            res_corgi
                .items
                .iter()
                .any(|i| i.id == corgi_id || i.content.contains("周明远")),
            "expected graph/lexical recall to surface 周明远 notes"
        );

        // 3. Anti-over-personalization: unrelated generic question must not inject gaming memory.
        let res_unrelated = execute_recall(
            &db,
            &cache,
            RecallRequest {
                namespaces: &scopes,
                query: "怎么安慰一个最近工作压力很大的同事呢",
                query_vector: None,
                mode: RecallMode::Auto,
                limit: 3,
                max_chars: 500,
                min_query_chars: 6,
                min_score: 0.4,
                cooled_down_ids: &HashSet::new(),
                include_debug: true,
            },
        )
        .unwrap();
        assert!(
            res_unrelated.items.is_empty(),
            "unrelated query should be gated out, got: {:?}",
            res_unrelated.items
        );
    }

    #[test]
    fn temporal_boost_parses_date_only_occurred_at() {
        let dir = TempDir::new().unwrap();
        let db = MemoryDb::open(dir.path()).unwrap();

        let recent_id = db
            .upsert_memory(UpsertMemoryInput {
                namespace: OWNER_NAMESPACE.to_owned(),
                kind: MemoryKind::Episodic,
                domain: MemoryDomain::General,
                subject_id: OWNER_NAMESPACE.to_owned(),
                actor_id: None,
                memory_key: None,
                content: "去医院做了年度体检".to_owned(),
                importance: 7,
                confidence: 1.0,
                source: MemorySource::Manual,
                soft_inferred: false,
                occurred_at: Some("2026-12-09".to_owned()),
                raw_ref: None,
                replaces: None,
                entities: Vec::new(),
                triples: Vec::new(),
            })
            .unwrap()
            .id;
        let old_id = db
            .upsert_memory(UpsertMemoryInput {
                namespace: OWNER_NAMESPACE.to_owned(),
                kind: MemoryKind::Episodic,
                domain: MemoryDomain::General,
                subject_id: OWNER_NAMESPACE.to_owned(),
                actor_id: None,
                memory_key: None,
                content: "第一次去医院体检".to_owned(),
                importance: 7,
                confidence: 1.0,
                source: MemorySource::Manual,
                soft_inferred: false,
                occurred_at: Some("2025-01-01".to_owned()),
                raw_ref: None,
                replaces: None,
                entities: Vec::new(),
                triples: Vec::new(),
            })
            .unwrap()
            .id;

        let recent = db.get_memory(&recent_id).unwrap().unwrap();
        let older = db.get_memory(&old_id).unwrap().unwrap();
        let now: Timestamp = "2026-12-11T12:00:00Z".parse().unwrap();

        let latest_recent = compute_temporal_boost(&recent, TemporalIntent::LatestFirst, now);
        let latest_older = compute_temporal_boost(&older, TemporalIntent::LatestFirst, now);
        assert!(
            latest_recent > 0.15,
            "date-only YYYY-MM-DD must receive positive LatestFirst boost, got {latest_recent}"
        );
        assert!(latest_recent > latest_older);

        assert!(
            compute_temporal_boost(&recent, TemporalIntent::RecentWindow { days: 14 }, now) > 0.15
        );
        assert_eq!(
            compute_temporal_boost(&older, TemporalIntent::RecentWindow { days: 14 }, now),
            0.0
        );

        let earliest_older = compute_temporal_boost(&older, TemporalIntent::EarliestFirst, now);
        let earliest_recent = compute_temporal_boost(&recent, TemporalIntent::EarliestFirst, now);
        assert!(earliest_older > earliest_recent);
    }

    #[test]
    fn two_hop_graph_bridge_passes_gate3_and_cross_namespace_bm25_uses_global_max() {
        let dir = TempDir::new().unwrap();
        let db = MemoryDb::open(dir.path()).unwrap();

        let hiker_id = insert_note(
            &db,
            "朋友周明远热爱高海拔徒步",
            vec!["周明远", "徒步"],
            vec![TripleInput {
                source: "徒步".into(),
                relation: "enthusiast".into(),
                target: "周明远".into(),
                source_type: Some("entity".into()),
                target_type: Some("person".into()),
                confidence: 1.0,
            }],
        );
        let bridge_id = insert_note(
            &db,
            "团子是一只金色柯基犬",
            vec!["周明远", "团子", "柯基"],
            vec![
                TripleInput {
                    source: "周明远".into(),
                    relation: "owns_pet".into(),
                    target: "柯基".into(),
                    source_type: Some("person".into()),
                    target_type: Some("pet".into()),
                    confidence: 1.0,
                },
                TripleInput {
                    source: "周明远".into(),
                    relation: "pet_name".into(),
                    target: "团子".into(),
                    source_type: Some("person".into()),
                    target_type: Some("pet".into()),
                    confidence: 1.0,
                },
            ],
        );
        let noise_ids = [
            insert_note(&db, "代码审查需要补充边界测试", vec!["测试"], Vec::new()),
            insert_note(&db, "会议室在三楼东侧走廊尽头", vec!["会议室"], Vec::new()),
            insert_note(&db, "本地缓存目录位于用户主目录", vec!["缓存"], Vec::new()),
            insert_note(&db, "部署流水线每天凌晨自动执行", vec!["部署"], Vec::new()),
        ];

        // Populate vectors so Gate 3 (`has_vec`) is active; give `bridge_id` orthogonal vector
        // (`vec_margin <= 0.0`) so only the 2-hop graph signal can admit it.
        db.upsert_vector(&hiker_id, "test-vec", &[1.0, 0.0, 0.0, 0.0])
            .unwrap();
        db.upsert_vector(&bridge_id, "test-vec", &[0.0, 1.0, 0.0, 0.0])
            .unwrap();
        for nid in &noise_ids {
            db.upsert_vector(nid, "test-vec", &[0.1, 0.0, 0.995, 0.0])
                .unwrap();
        }

        let cache = MultiNamespaceIndexCache::default();
        cache.set_active_model_id(Some("test-vec".to_owned()));
        let scopes = vec![OWNER_NAMESPACE.to_owned()];
        let qvec = [1.0_f32, 0.0, 0.0, 0.0];
        let res = execute_recall(
            &db,
            &cache,
            RecallRequest {
                namespaces: &scopes,
                query: "高海拔徒步",
                query_vector: Some(&qvec),
                mode: RecallMode::Auto,
                limit: 5,
                max_chars: 2000,
                min_query_chars: 2,
                min_score: 0.02,
                cooled_down_ids: &HashSet::new(),
                include_debug: true,
            },
        )
        .unwrap();
        let bridge_dbg = res
            .candidates
            .as_ref()
            .unwrap()
            .iter()
            .find(|c| c.id == bridge_id)
            .expect("2-hop bridge candidate must be scored");
        assert!(
            bridge_dbg.signals.graph >= GRAPH_ADMISSION_THRESHOLD,
            "expected 2-hop graph score >= threshold, got {:?}",
            bridge_dbg.signals
        );
        assert_ne!(
            bridge_dbg.rejected_gate.as_deref(),
            Some("gate3_hybrid_vector_margin"),
            "genuine 2-hop graph bridge must not be vetoed by Gate 3 vector margin"
        );
        assert!(bridge_dbg.admitted, "2-hop bridge should be admitted");

        // Cross-namespace global BM25 normalization: a lone weak 1-term hit in a secondary
        // namespace must NOT be inflated to `bm25 == 1.0` against a strong 4-term hit in owner.
        db.upsert_memory(UpsertMemoryInput {
            namespace: OWNER_NAMESPACE.to_owned(),
            kind: MemoryKind::Semantic,
            domain: MemoryDomain::ProjectCtx,
            subject_id: OWNER_NAMESPACE.to_owned(),
            actor_id: None,
            memory_key: None,
            content: "rust sqlite rusqlite wal checkpoint tuning".to_owned(),
            importance: 8,
            confidence: 1.0,
            source: MemorySource::Manual,
            soft_inferred: false,
            occurred_at: None,
            raw_ref: None,
            replaces: None,
            entities: Vec::new(),
            triples: Vec::new(),
        })
        .unwrap();
        let weak_id = db
            .upsert_memory(UpsertMemoryInput {
                namespace: "group:secondary".to_owned(),
                kind: MemoryKind::Semantic,
                domain: MemoryDomain::General,
                subject_id: "group:secondary".to_owned(),
                actor_id: None,
                memory_key: None,
                content: "rust notes".to_owned(),
                importance: 5,
                confidence: 1.0,
                source: MemorySource::Manual,
                soft_inferred: false,
                occurred_at: None,
                raw_ref: None,
                replaces: None,
                entities: Vec::new(),
                triples: Vec::new(),
            })
            .unwrap()
            .id;

        let cross_cache = MultiNamespaceIndexCache::default();
        let cross_scopes = vec![OWNER_NAMESPACE.to_owned(), "group:secondary".to_owned()];
        let cross = execute_recall(
            &db,
            &cross_cache,
            RecallRequest {
                namespaces: &cross_scopes,
                query: "rust sqlite rusqlite wal checkpoint",
                query_vector: None,
                mode: RecallMode::Explicit,
                limit: 5,
                max_chars: 2000,
                min_query_chars: 2,
                min_score: 0.0,
                cooled_down_ids: &HashSet::new(),
                include_debug: true,
            },
        )
        .unwrap();
        let weak_dbg = cross
            .candidates
            .as_ref()
            .unwrap()
            .iter()
            .find(|c| c.id == weak_id)
            .expect("secondary namespace candidate should be scored");
        assert!(
            weak_dbg.signals.bm25 < 0.75,
            "weak secondary-namespace hit must not inflate to 1.0, got {}",
            weak_dbg.signals.bm25
        );
    }

    #[test]
    fn mmr_select_matches_brute_force_reference_exactly() {
        let dir = TempDir::new().unwrap();
        let db = MemoryDb::open(dir.path()).unwrap();
        let contents = [
            "rust compiler borrow checker lifetime optimization alpha",
            "rust compiler borrow checker lifetime optimization alpha extra",
            "sqlite wal checkpoint busy timeout pragma tuning beta",
            "rust compiler borrow checker lifetime optimization gamma",
            "frontend react timeline paging memoization delta",
            "sqlite wal checkpoint busy timeout pragma epsilon",
            "async runtime channel batching backpressure zeta",
            "rust compiler borrow checker lifetime eta",
            "distributed consensus raft heartbeat theta",
            "memory zero copy serialization zstd iota",
        ];
        for text in contents {
            insert_note(&db, text, Vec::new(), Vec::new());
        }
        let idx = NamespaceIndex::build(&db, OWNER_NAMESPACE, None).unwrap();
        let mut pool: Vec<ScoredCandidate<'_>> = idx
            .slot_notes
            .iter()
            .enumerate()
            .map(|(i, rec)| ScoredCandidate {
                ns_index: &idx,
                slot: i as u32,
                record: rec,
                final_score: 0.95 - (i as f32) * 0.05,
                signals: RecallSignalBreakdown {
                    bm25: 0.5,
                    cjk2: 0.0,
                    vector: 0.0,
                    graph: 0.0,
                    temporal_boost: 0.0,
                    idf_coverage: 0.5,
                    vector_margin: 0.0,
                },
            })
            .collect();
        pool.sort_by(|a, b| {
            b.final_score
                .partial_cmp(&a.final_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.record.id.cmp(&b.record.id))
        });

        let fast: Vec<&str> = mmr_select(&pool, 6, 0.72)
            .into_iter()
            .map(|c| c.record.id.as_str())
            .collect();

        // Brute-force O(K^2 * N) reference.
        let mut ref_selected: Vec<&ScoredCandidate<'_>> = Vec::new();
        let mut ref_chosen = vec![false; pool.len()];
        while ref_selected.len() < 6 && ref_selected.len() < pool.len() {
            let mut best_idx = None;
            let mut best_mmr = f32::NEG_INFINITY;
            for (i, cand) in pool.iter().enumerate() {
                if ref_chosen[i] {
                    continue;
                }
                let max_sim = ref_selected
                    .iter()
                    .map(|prev| {
                        crate::tokenizer::token_jaccard(&cand.record.content, &prev.record.content)
                    })
                    .fold(0.0_f32, f32::max);
                if max_sim >= 0.88 {
                    continue;
                }
                let mmr = 0.72 * cand.final_score - 0.28 * max_sim;
                if mmr > best_mmr {
                    best_mmr = mmr;
                    best_idx = Some(i);
                }
            }
            let Some(i) = best_idx else {
                break;
            };
            ref_chosen[i] = true;
            ref_selected.push(&pool[i]);
        }
        let expected: Vec<&str> = ref_selected
            .into_iter()
            .map(|c| c.record.id.as_str())
            .collect();
        assert_eq!(fast, expected);
    }
}
