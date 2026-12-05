//! In-memory multi-view namespace index, 6-gate anti-over-personalization auto-recall,
//! 4-signal score-aware RRF explicit search, and total-edge-weight-normalized 2-hop PPR.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use jiff::Timestamp;
use parking_lot::RwLock;

use crate::{
    db::{DbResult, MemoryDb, char_prefix},
    embedding::cosine_similarity,
    model::{
        GraphEdge, GraphNode, MemoryKind, MemoryRecord, RecallCandidateDebug, RecallItem,
        RecallMode, RecallOutput, RecallSignalBreakdown, TrustLevel,
    },
    tokenizer::{
        TemporalIntent, detect_temporal_intent, extract_cjk2_bigrams, extract_hard_qualifiers,
        is_generic_graph_term, is_immediate_tool_command, is_skip_auto_recall_query,
        preprocess_recall_query, query_matches_node_name, token_jaccard, tokenize_bm25,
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
    touched: Vec<u32>,
}

impl Cjk2Scratch {
    fn new() -> Self {
        Self {
            query_gen: 0,
            marks: Vec::new(),
            scores: Vec::new(),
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
        }
        self.touched.clear();
    }

    fn add(&mut self, slot: u32, delta: f32) {
        let idx = slot as usize;
        if self.marks[idx] != self.query_gen {
            self.marks[idx] = self.query_gen;
            self.scores[idx] = delta;
            self.touched.push(slot);
        } else {
            self.scores[idx] += delta;
        }
    }
}

thread_local! {
    static CJK2_SCRATCH: RefCell<Cjk2Scratch> = RefCell::new(Cjk2Scratch::new());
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
        let trust_level = db.namespace_trust(namespace)?;
        let slot_notes = db.load_recallable_memories(namespace)?;
        let (nodes, edges) = db.load_active_graph(namespace)?;
        let vectors = match active_model_id {
            Some(mid) => db.load_vectors_for_namespace(namespace, mid)?,
            None => std::collections::BTreeMap::new(),
        };

        let mut id_to_slot = HashMap::with_capacity(slot_notes.len());
        let mut bm25_postings: HashMap<String, Vec<(u32, u16)>> = HashMap::new();
        let mut cjk2_postings: HashMap<u32, Vec<(u32, u16)>> = HashMap::new();
        let mut doc_lens = Vec::with_capacity(slot_notes.len());
        let mut total_len = 0usize;

        for (slot_idx, rec) in slot_notes.iter().enumerate() {
            let slot = slot_idx as u32;
            id_to_slot.insert(rec.id.clone(), slot);

            let mut combined = rec.content.clone();
            if let Some(ref k) = rec.memory_key {
                combined.push(' ');
                combined.push_str(k);
            }
            for e in &rec.entities {
                combined.push(' ');
                combined.push_str(e);
            }

            let tokens = tokenize_bm25(&combined, true);
            doc_lens.push(tokens.len() as u32);
            total_len += tokens.len();

            let mut tf_map: HashMap<String, u16> = HashMap::new();
            for t in tokens {
                let c = tf_map.entry(t).or_insert(0);
                *c = c.saturating_add(1);
            }
            for (term, tf) in tf_map {
                bm25_postings.entry(term).or_default().push((slot, tf));
            }

            let bigrams = extract_cjk2_bigrams(&combined);
            let mut bg_tf: HashMap<u32, u16> = HashMap::new();
            for k in bigrams {
                let c = bg_tf.entry(k).or_insert(0);
                *c = c.saturating_add(1);
            }
            for (key, tf) in bg_tf {
                cjk2_postings.entry(key).or_default().push((slot, tf));
            }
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

    fn score_bm25(
        &self,
        query_tokens: &[String],
    ) -> (HashMap<u32, f32>, HashMap<u32, f32>, HashMap<u32, f32>) {
        const K1: f32 = 1.2;
        const B: f32 = 0.75;

        let mut unique_terms: Vec<&str> = Vec::new();
        let mut seen = HashSet::new();
        for t in query_tokens {
            if seen.insert(t.as_str()) {
                unique_terms.push(t.as_str());
            }
        }

        let mut total_query_idf = 0.0_f32;
        let mut max_query_idf = 0.0_f32;
        let mut scores: HashMap<u32, f32> = HashMap::new();
        let mut matched_idf_sum: HashMap<u32, f32> = HashMap::new();
        let mut matched_max_idf: HashMap<u32, f32> = HashMap::new();

        for term in unique_terms {
            let Some(postings) = self.bm25_postings.get(term) else {
                // Unknown query term still carries high theoretical IDF so coverage ratio reflects
                // misses.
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
                *scores.entry(slot).or_insert(0.0) += delta;
                *matched_idf_sum.entry(slot).or_insert(0.0) += idf;
                let m = matched_max_idf.entry(slot).or_insert(0.0);
                if idf > *m {
                    *m = idf;
                }
            }
        }

        let mut coverage = HashMap::with_capacity(matched_idf_sum.len());
        if total_query_idf > 0.0 {
            for (slot, sum) in matched_idf_sum {
                coverage.insert(slot, (sum / total_query_idf).clamp(0.0, 1.0));
            }
        }
        let mut max_ratio = HashMap::with_capacity(matched_max_idf.len());
        if max_query_idf > 0.0 {
            for (slot, m) in matched_max_idf {
                max_ratio.insert(slot, (m / max_query_idf).clamp(0.0, 1.0));
            }
        }
        (scores, coverage, max_ratio)
    }

    /// Zero-allocation compact u32 CJK bigram scoring using thread-local generation scratch.
    /// Returns `(ranked_scores, query_unique_bigram_count, matched_count_per_slot)`.
    fn score_cjk2(&self, query_bigrams: &[u32]) -> (Vec<(u32, f32)>, usize, HashMap<u32, usize>) {
        if query_bigrams.is_empty() || self.cjk2_postings.is_empty() {
            return (Vec::new(), 0, HashMap::new());
        }
        let mut unique_keys = Vec::new();
        let mut seen = HashSet::new();
        for &k in query_bigrams {
            if seen.insert(k) {
                unique_keys.push(k);
            }
        }
        let unique_count = unique_keys.len();
        let slot_count = self.slot_notes.len();
        let mut match_counts: HashMap<u32, usize> = HashMap::new();
        let ranked = CJK2_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            scratch.begin(slot_count);
            for k in unique_keys {
                if let Some(postings) = self.cjk2_postings.get(&k) {
                    let idf = self.idf(postings.len());
                    for &(slot, tf) in postings {
                        let tf_weight = 1.0 + (f32::from(tf)).ln();
                        scratch.add(slot, idf * tf_weight);
                        *match_counts.entry(slot).or_insert(0) += 1;
                    }
                }
            }
            let mut out: Vec<(u32, f32)> = scratch
                .touched
                .iter()
                .map(|&slot| (slot, scratch.scores[slot as usize]))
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
        (ranked, unique_count, match_counts)
    }

    fn score_vectors(&self, query_vec: &[f32]) -> (Vec<(u32, f32)>, f32) {
        if !self.vector_space.is_populated() || query_vec.len() != self.vector_space.dims {
            return (Vec::new(), 0.0);
        }
        let mut sims = Vec::with_capacity(self.slot_notes.len());
        for slot in 0..self.slot_notes.len() {
            if let Some(v) = self.vector_space.vector_for_slot(slot) {
                sims.push((slot as u32, cosine_similarity(query_vec, v)));
            }
        }
        sims.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        // Background similarity = median of tail outside Top-3 (or full median for small sets).
        let bg_sim = if sims.len() <= 3 {
            sims.last().map(|s| s.1).unwrap_or(0.0)
        } else {
            let tail = &sims[3..];
            tail[tail.len() / 2].1
        };
        (sims, bg_sim)
    }
}

/// Lazy-loaded LRU cache of per-namespace in-memory indexes.
pub(crate) struct MultiNamespaceIndexCache {
    cache: RwLock<HashMap<String, Arc<NamespaceIndex>>>,
    order: RwLock<VecDeque<String>>,
    model_id: RwLock<Option<String>>,
}

impl Default for MultiNamespaceIndexCache {
    fn default() -> Self {
        Self {
            cache: RwLock::new(HashMap::new()),
            order: RwLock::new(VecDeque::new()),
            model_id: RwLock::new(None),
        }
    }
}

impl MultiNamespaceIndexCache {
    pub(crate) fn set_active_model_id(&self, model_id: Option<String>) {
        let mut cur = self.model_id.write();
        if *cur != model_id {
            *cur = model_id;
            self.cache.write().clear();
            self.order.write().clear();
        }
    }

    pub(crate) fn invalidate(&self, namespace: &str) {
        self.cache.write().remove(namespace);
    }

    pub(crate) fn invalidate_all(&self) {
        self.cache.write().clear();
        self.order.write().clear();
    }

    pub(crate) fn get_or_load(
        &self,
        db: &MemoryDb,
        namespace: &str,
    ) -> DbResult<Arc<NamespaceIndex>> {
        if let Some(hit) = self.cache.read().get(namespace).cloned() {
            return Ok(hit);
        }
        let model_id = self.model_id.read().clone();
        let built = Arc::new(NamespaceIndex::build(db, namespace, model_id.as_deref())?);
        let mut cache = self.cache.write();
        let mut order = self.order.write();
        if cache.len() >= MAX_CACHED_NAMESPACES
            && let Some(old) = order.pop_front()
        {
            cache.remove(&old);
        }
        cache.insert(namespace.to_owned(), Arc::clone(&built));
        order.push_back(namespace.to_owned());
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

    // Load all requested namespace indexes upfront.
    let mut ns_indexes = Vec::with_capacity(req.namespaces.len());
    for ns in req.namespaces {
        if let Ok(idx) = cache.get_or_load(db, ns)
            && !idx.slot_notes.is_empty()
        {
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

    let now_ts = Timestamp::now();
    let mut admitted_pool: Vec<ScoredCandidate<'_>> = Vec::new();
    let mut debug_rows: Vec<RecallCandidateDebug> = Vec::new();
    let mut max_bg_sim = 0.0_f32;

    for idx in &ns_indexes {
        let (bm25_map, idf_cov_map, idf_max_map) = idx.score_bm25(&query_tokens);
        let (cjk2_ranked, cjk2_query_unique, cjk2_match_counts) = idx.score_cjk2(&query_bigrams);
        let cjk2_map: HashMap<u32, f32> = cjk2_ranked.iter().copied().collect();

        let (vec_ranked, bg_sim) = match req.query_vector {
            Some(qv) => idx.score_vectors(qv),
            None => (Vec::new(), 0.0),
        };
        max_bg_sim = max_bg_sim.max(bg_sim);
        let vec_map: HashMap<u32, f32> = vec_ranked.iter().copied().collect();

        // Seed slots from top lexical/vector hits for graph backflow attenuation.
        let mut seed_slots = HashSet::new();
        for (&slot, &sc) in &bm25_map {
            if sc > 0.0 {
                seed_slots.insert(slot);
            }
        }
        for &(slot, _) in cjk2_ranked.iter().take(5) {
            seed_slots.insert(slot);
        }
        let graph_map = idx.graph.score_query(&query_lower, &seed_slots);

        // Compute normalized ranks for RRF.
        let bm25_ranks = ranks_from_map(&bm25_map);
        let cjk2_ranks = ranks_from_slice(&cjk2_ranked);
        let vec_ranks = ranks_from_slice(&vec_ranked);
        let graph_ranks = ranks_from_map(&graph_map);

        let bm25_max = bm25_map.values().copied().fold(0.0_f32, f32::max).max(1e-6);
        let cjk2_max = cjk2_ranked.first().map(|x| x.1).unwrap_or(0.0).max(1e-6);
        let graph_max = graph_map
            .values()
            .copied()
            .fold(0.0_f32, f32::max)
            .max(1e-6);
        let has_vec = !vec_ranked.is_empty();

        // Collect union of candidate slots touched by any signal.
        let mut candidate_slots = HashSet::new();
        candidate_slots.extend(bm25_map.keys().copied());
        candidate_slots.extend(cjk2_map.keys().copied());
        candidate_slots.extend(graph_map.keys().copied());
        for &(slot, sim) in vec_ranked.iter().take(48) {
            if sim > 0.25 {
                candidate_slots.insert(slot);
            }
        }

        for slot in candidate_slots {
            let rec = &idx.slot_notes[slot as usize];
            let bm25_raw = bm25_map.get(&slot).copied().unwrap_or(0.0);
            let bm25_norm = bm25_raw / bm25_max;
            let cjk2_raw = cjk2_map.get(&slot).copied().unwrap_or(0.0);
            let cjk2_norm = if cjk2_raw > 0.0 {
                cjk2_raw / cjk2_max
            } else {
                0.0
            };
            let vec_sim = vec_map.get(&slot).copied().unwrap_or(0.0);
            let vec_margin = if has_vec { vec_sim - bg_sim } else { 0.0 };
            let graph_raw = graph_map.get(&slot).copied().unwrap_or(0.0);
            let graph_norm = if graph_raw > 0.0 {
                graph_raw / graph_max
            } else {
                0.0
            };
            let idf_cov = idf_cov_map.get(&slot).copied().unwrap_or(0.0);
            let idf_max_ratio = idf_max_map.get(&slot).copied().unwrap_or(0.0);
            let cjk2_cov = if cjk2_query_unique > 0 {
                (cjk2_match_counts.get(&slot).copied().unwrap_or(0) as f32)
                    / (cjk2_query_unique as f32)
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
                    if let Some(&r) = bm25_ranks.get(&slot) {
                        rrf += (w_bm25 / w_sum)
                            * (1.0 / (RRF_K + r as f32) * RRF_K * 0.5 + bm25_norm * 0.5);
                    }
                    if has_vec && let Some(&r) = vec_ranks.get(&slot) {
                        rrf += (w_vec / w_sum)
                            * (1.0 / (RRF_K + r as f32) * RRF_K * 0.5 + vec_sim.max(0.0) * 0.5);
                    }
                    if let Some(&r) = cjk2_ranks.get(&slot) {
                        rrf += (w_cjk2 / w_sum)
                            * (1.0 / (RRF_K + r as f32) * RRF_K * 0.5 + cjk2_norm * 0.5);
                    }
                    if let Some(&r) = graph_ranks.get(&slot) {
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
                        let multi_doc = idx.slot_notes.len() >= 4;
                        let coverage = idf_cov.max(cjk2_cov);
                        let passes_idf = !multi_doc
                            || coverage >= 0.28
                            || (idf_max_ratio >= 0.85 && coverage >= 0.18)
                            || graph_raw >= GRAPH_ADMISSION_THRESHOLD;
                        if !passes_idf {
                            rejected_gate = Some("gate2_low_idf_coverage");
                        } else if has_vec
                            && bm25_raw == 0.0
                            && cjk2_raw == 0.0
                            && vec_margin < 0.035
                        {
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
        background_similarity: max_bg_sim,
        skipped_reason: None,
        candidates: req.include_debug.then_some(debug_rows),
    })
}

fn mmr_select<'a>(
    pool: &'a [ScoredCandidate<'a>],
    limit: usize,
    lambda: f32,
) -> Vec<&'a ScoredCandidate<'a>> {
    let mut selected: Vec<&'a ScoredCandidate<'a>> = Vec::new();
    let mut chosen = vec![false; pool.len()];

    while selected.len() < limit && selected.len() < pool.len() {
        let mut best_idx: Option<usize> = None;
        let mut best_mmr = f32::NEG_INFINITY;

        for (i, cand) in pool.iter().enumerate() {
            if chosen[i] {
                continue;
            }
            let max_sim = selected
                .iter()
                .map(|prev| candidate_similarity(cand, prev))
                .fold(0.0_f32, f32::max);
            // Hard diversity suppression when near-duplicate already picked.
            if max_sim >= 0.88 {
                continue;
            }
            let mmr = lambda * cand.final_score - (1.0 - lambda) * max_sim;
            if mmr > best_mmr {
                best_mmr = mmr;
                best_idx = Some(i);
            }
        }
        let Some(idx) = best_idx else {
            break;
        };
        chosen[idx] = true;
        selected.push(&pool[idx]);
    }
    selected
}

fn candidate_similarity(a: &ScoredCandidate<'_>, b: &ScoredCandidate<'_>) -> f32 {
    if a.ns_index.namespace == b.ns_index.namespace
        && let (Some(va), Some(vb)) = (
            a.ns_index.vector_space.vector_for_slot(a.slot as usize),
            b.ns_index.vector_space.vector_for_slot(b.slot as usize),
        )
    {
        return cosine_similarity(va, vb).max(0.0);
    }
    token_jaccard(&a.record.content, &b.record.content)
}

fn matches_any_hard_qualifier(content: &str, qualifiers: &[String]) -> bool {
    let lower = content.to_lowercase();
    qualifiers
        .iter()
        .any(|q| query_matches_node_name(&lower, q))
}

fn compute_temporal_boost(rec: &MemoryRecord, intent: TemporalIntent, now: Timestamp) -> f32 {
    if intent == TemporalIntent::None {
        return 0.0;
    }
    let anchor = rec.occurred_at.as_deref().unwrap_or(&rec.recorded_at);
    let Ok(ts) = anchor.parse::<Timestamp>() else {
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

fn ranks_from_map(map: &HashMap<u32, f32>) -> HashMap<u32, usize> {
    let mut pairs: Vec<(u32, f32)> = map.iter().map(|(&k, &v)| (k, v)).collect();
    pairs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    ranks_from_slice(&pairs)
}

fn ranks_from_slice(ranked: &[(u32, f32)]) -> HashMap<u32, usize> {
    ranked
        .iter()
        .enumerate()
        .map(|(rank, &(slot, _))| (slot, rank + 1))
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
}
