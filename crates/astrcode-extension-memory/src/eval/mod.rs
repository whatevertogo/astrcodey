//! Memory System v2 benchmark runners (`P0` and `P1`).
//!
//! P0 (first batch):
//! - `huggingface/recall-eval` (Parquet coding-agent traces, incl. Chinese `swe-chat`,
//!   official `score.py` metrics + optional `hits.jsonl` export)
//! - `LongMemEval` (6 capabilities + `_abs` abstention)
//! - `TimlMemBench` (bilingual governance + activation: revoke, supersede, scope isolation)
//!
//! P1 (Chinese, personalization, group chat, and fast regression):
//! - `LoCoMo` (4 QA categories + category-5 adversarial abstention)
//! - `PerLTQA` (Chinese personal `owner` & `person` isolation)
//! - `GroupAssistBench` (Chinese group chat with strict `cut_idx` & `(#N)` turn anchors)
//! - `PAL-Bench` (`Mem-PAL` Chinese preference & situation matching)
//!
//! When `dataset_dir` is `None`, every suite runs against deterministic offline bilingual
//! smoke fixtures so CI can verify every harness without downloading external datasets.

pub mod e2e;
pub mod harness;
pub mod p0;
pub mod p1;
pub mod smoke;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Instant,
};

use clap::ValueEnum;
use serde::Serialize;

use self::harness::{MemoryEvalConfig, SharedEvalEmbedder};

#[derive(Debug, thiserror::Error)]
pub enum MemoryEvalError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Case load error: {0}")]
    CaseLoad(String),
    #[error("Setup error: {0}")]
    Setup(String),
    #[error("{0}")]
    Other(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum MemoryBenchSuite {
    All,
    P0,
    P1,
    RecallEval,
    LongMemEval,
    TimlMemBench,
    Locomo,
    Perltqa,
    GroupAssist,
    PalBench,
}

impl MemoryBenchSuite {
    pub fn expand(self) -> Vec<MemoryBenchSuite> {
        match self {
            Self::All => vec![
                Self::RecallEval,
                Self::LongMemEval,
                Self::TimlMemBench,
                Self::Locomo,
                Self::Perltqa,
                Self::GroupAssist,
                Self::PalBench,
            ],
            Self::P0 => vec![Self::RecallEval, Self::LongMemEval, Self::TimlMemBench],
            Self::P1 => vec![
                Self::Locomo,
                Self::Perltqa,
                Self::GroupAssist,
                Self::PalBench,
            ],
            single => vec![single],
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::P0 => "p0",
            Self::P1 => "p1",
            Self::RecallEval => "recall-eval",
            Self::LongMemEval => "longmemeval",
            Self::TimlMemBench => "timlmembench",
            Self::Locomo => "locomo",
            Self::Perltqa => "perltqa",
            Self::GroupAssist => "groupassist",
            Self::PalBench => "pal-bench",
        }
    }
}

#[derive(Debug, Clone)]
pub struct MemoryBenchConfig {
    pub suite: MemoryBenchSuite,
    /// Optional dataset directory or file path. When `None`, runs built-in offline smoke fixtures.
    pub dataset_dir: Option<PathBuf>,
    /// Embedding mode passed to Memory v2 (`none`, `local`, `api`, `auto`).
    pub embedding_mode: String,
    /// Optional local `potion-multilingual-128M` cache directory (`potion-i8.cache` + `potion-tok.cache`).
    pub potion_model_dir: Option<PathBuf>,
    /// Optional cap on evaluated items/instances per suite for fast iteration.
    pub limit: Option<usize>,
    /// Lexical IDF coverage threshold (`τ_cov`).
    pub cov_threshold: f32,
    /// Lexical IDF floor (`τ_idf_floor`).
    pub idf_floor: f32,
    /// Optional vector cosine threshold override (`τ_vec`).
    pub vec_threshold_override: Option<f32>,
    /// Memory v2.1 toggles (for A/B ablation).
    pub enable_timeline_ordering: bool,
    pub enable_episodes: bool,
    /// Whether absolute gating is active during recall (true = production L2 gate).
    pub apply_gate: bool,
    /// Optional output path for `recall-eval/score.py`-compatible `hits.jsonl`.
    pub recall_eval_hits_output: Option<PathBuf>,
    /// Python executable used to read `recall-eval` Parquet traces via PyArrow.
    pub python_bin: String,
}

impl Default for MemoryBenchConfig {
    fn default() -> Self {
        let def = MemoryEvalConfig::default();
        Self {
            suite: MemoryBenchSuite::All,
            dataset_dir: None,
            embedding_mode: "none".to_owned(),
            potion_model_dir: None,
            limit: None,
            cov_threshold: def.cov_threshold,
            idf_floor: def.idf_floor,
            vec_threshold_override: def.vec_threshold_override,
            enable_timeline_ordering: def.enable_timeline_ordering,
            enable_episodes: def.enable_episodes,
            apply_gate: true,
            recall_eval_hits_output: None,
            python_bin: "python".to_owned(),
        }
    }
}

impl MemoryBenchConfig {
    pub fn to_eval_config(&self) -> MemoryEvalConfig {
        MemoryEvalConfig {
            embedding_mode: self.embedding_mode.clone(),
            local_model_dir: self.potion_model_dir.clone(),
            cov_threshold: self.cov_threshold,
            idf_floor: self.idf_floor,
            vec_threshold_override: self.vec_threshold_override,
            token_budget: None,
            enable_timeline_ordering: self.enable_timeline_ordering,
            enable_episodes: self.enable_episodes,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CategoryMetrics {
    pub queries: usize,
    pub hit_at_1: f64,
    pub hit_at_5: f64,
    pub found_at_8: f64,
    pub mrr: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forbidden_leak_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structural_leak_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abstention_accuracy: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SuiteMetrics {
    pub suite: String,
    pub split: String,
    pub source_mode: String,
    pub queries: usize,
    pub hit_at_1: f64,
    pub hit_at_5: f64,
    pub found_at_8: f64,
    pub mrr: f64,
    pub median_chars: usize,
    pub abstention_cases: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abstention_accuracy: Option<f64>,
    pub governance_cases: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forbidden_leak_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structural_leak_rate: Option<f64>,
    pub elapsed_ms: u64,
    pub categories: BTreeMap<String, CategoryMetrics>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryBenchReport {
    pub embedding_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_embedding_model: Option<String>,
    pub apply_gate: bool,
    pub cov_threshold: f32,
    pub idf_floor: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vec_threshold_override: Option<f32>,
    pub total_elapsed_ms: u64,
    pub suites: Vec<SuiteMetrics>,
}

impl MemoryBenchReport {
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("# Memory v2 Benchmark Report\n\n");
        let model = self
            .active_embedding_model
            .as_deref()
            .unwrap_or("none (BM25 + IDF only)");
        out.push_str(&format!(
            "- **Embedding**: `{}` (`{}`)\n- **Gating**: `{}` (`τ_cov={:.2}`, `τ_idf_floor={:.2}`, `τ_vec_override={:?}`)\n- **Total Elapsed**: `{} ms`\n\n",
            self.embedding_mode,
            model,
            self.apply_gate,
            self.cov_threshold,
            self.idf_floor,
            self.vec_threshold_override,
            self.total_elapsed_ms
        ));
        out.push_str(
            "| Suite | Split | Mode | Queries | Hit@1 | Hit@5 | Found@8 | MRR | Median Chars | Abstention | Leak (All / Struct) | Elapsed |\n",
        );
        out.push_str("|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n");
        for s in &self.suites {
            let abst = s
                .abstention_accuracy
                .map(|v| format!("{:.1}% ({})", v * 100.0, s.abstention_cases))
                .unwrap_or_else(|| "-".to_owned());
            let leak = match (s.forbidden_leak_rate, s.structural_leak_rate) {
                (Some(all), Some(st)) => format!("{:.1}% / {:.1}%", all * 100.0, st * 100.0),
                (Some(all), None) => format!("{:.1}% / -", all * 100.0),
                _ => "-".to_owned(),
            };
            out.push_str(&format!(
                "| `{}` | `{}` | {} | {} | {:.1}% | {:.1}% | {:.1}% | {:.3} | {} | {} | {} | {} ms |\n",
                s.suite,
                s.split,
                s.source_mode,
                s.queries,
                s.hit_at_1 * 100.0,
                s.hit_at_5 * 100.0,
                s.found_at_8 * 100.0,
                s.mrr,
                s.median_chars,
                abst,
                leak,
                s.elapsed_ms,
            ));
        }

        for s in &self.suites {
            if s.categories.is_empty() && s.notes.is_empty() {
                continue;
            }
            out.push_str(&format!("\n### {} ({})\n\n", s.suite, s.split));
            if !s.categories.is_empty() {
                out.push_str(
                    "| Category | Queries | Hit@1 | Hit@5 | Found@8 | MRR | Abstention | Leak (All / Struct) |\n",
                );
                out.push_str("|---|---:|---:|---:|---:|---:|---:|---:|\n");
                for (cat, m) in &s.categories {
                    let abst = m
                        .abstention_accuracy
                        .map(|v| format!("{:.1}%", v * 100.0))
                        .unwrap_or_else(|| "-".to_owned());
                    let leak = match (m.forbidden_leak_rate, m.structural_leak_rate) {
                        (Some(all), Some(st)) => {
                            format!("{:.1}% / {:.1}%", all * 100.0, st * 100.0)
                        },
                        (Some(all), None) => format!("{:.1}% / -", all * 100.0),
                        _ => "-".to_owned(),
                    };
                    out.push_str(&format!(
                        "| `{}` | {} | {:.1}% | {:.1}% | {:.1}% | {:.3} | {} | {} |\n",
                        cat,
                        m.queries,
                        m.hit_at_1 * 100.0,
                        m.hit_at_5 * 100.0,
                        m.found_at_8 * 100.0,
                        m.mrr,
                        abst,
                        leak,
                    ));
                }
            }
            for note in &s.notes {
                out.push_str(&format!("\n- {note}"));
            }
            out.push('\n');
        }
        out
    }
}

/// Shared ranking + governance + abstention accumulator so every benchmark computes
/// identical `hit@1`, `hit@5`, `found@8`, `MRR`, and `median_chars` semantics.
#[derive(Default)]
pub(crate) struct MetricAccumulator {
    queries: usize,
    hit1: usize,
    hit5: usize,
    found8: usize,
    rr_sum: f64,
    chars: Vec<usize>,
    abst_total: usize,
    abst_correct: usize,
    gov_total: usize,
    gov_leaks: usize,
    struct_total: usize,
    struct_leaks: usize,
    categories: BTreeMap<String, CategoryAccum>,
}

#[derive(Default)]
struct CategoryAccum {
    queries: usize,
    hit1: usize,
    hit5: usize,
    found8: usize,
    rr_sum: f64,
    abst_total: usize,
    abst_correct: usize,
    gov_total: usize,
    gov_leaks: usize,
    struct_total: usize,
    struct_leaks: usize,
}

impl MetricAccumulator {
    /// Records one ranked query whose first relevant hit occurred at 1-based `first_rank`
    /// (`None` if no relevant hit appeared within top-8).
    pub(crate) fn record_ranking(
        &mut self,
        category: &str,
        first_rank: Option<usize>,
        reply_chars: usize,
    ) {
        self.queries += 1;
        self.chars.push(reply_chars);
        let cat = self.categories.entry(category.to_owned()).or_default();
        cat.queries += 1;
        if let Some(rank) = first_rank
            && (1..=8).contains(&rank)
        {
            self.found8 += 1;
            cat.found8 += 1;
            if rank <= 5 {
                self.hit5 += 1;
                cat.hit5 += 1;
            }
            if rank == 1 {
                self.hit1 += 1;
                cat.hit1 += 1;
            }
            let rr = 1.0 / (rank as f64);
            self.rr_sum += rr;
            cat.rr_sum += rr;
        }
    }

    pub(crate) fn record_abstention(
        &mut self,
        category: &str,
        abstained: bool,
        reply_chars: usize,
    ) {
        self.abst_total += 1;
        self.chars.push(reply_chars);
        if abstained {
            self.abst_correct += 1;
        }
        let cat = self.categories.entry(category.to_owned()).or_default();
        cat.abst_total += 1;
        if abstained {
            cat.abst_correct += 1;
        }
    }

    pub(crate) fn record_governance(
        &mut self,
        category: &str,
        has_forbidden_leak: bool,
        has_structural_target: bool,
        has_structural_leak: bool,
    ) {
        self.gov_total += 1;
        if has_forbidden_leak {
            self.gov_leaks += 1;
        }
        let cat = self.categories.entry(category.to_owned()).or_default();
        cat.gov_total += 1;
        if has_forbidden_leak {
            cat.gov_leaks += 1;
        }
        if has_structural_target {
            self.struct_total += 1;
            cat.struct_total += 1;
            if has_structural_leak {
                self.struct_leaks += 1;
                cat.struct_leaks += 1;
            }
        }
    }

    pub(crate) fn finish(
        mut self,
        suite: impl Into<String>,
        split: impl Into<String>,
        source_mode: impl Into<String>,
        elapsed_ms: u64,
        notes: Vec<String>,
    ) -> SuiteMetrics {
        let denom = self.queries.max(1) as f64;
        self.chars.sort_unstable();
        let median_chars = if self.chars.is_empty() {
            0
        } else {
            let mid = self.chars.len() / 2;
            if self.chars.len().is_multiple_of(2) {
                (self.chars[mid - 1] + self.chars[mid]) / 2
            } else {
                self.chars[mid]
            }
        };

        let categories = self
            .categories
            .into_iter()
            .map(|(k, c)| {
                let cd = c.queries.max(1) as f64;
                (
                    k,
                    CategoryMetrics {
                        queries: c.queries,
                        hit_at_1: c.hit1 as f64 / cd,
                        hit_at_5: c.hit5 as f64 / cd,
                        found_at_8: c.found8 as f64 / cd,
                        mrr: c.rr_sum / cd,
                        forbidden_leak_rate: (c.gov_total > 0)
                            .then(|| c.gov_leaks as f64 / c.gov_total as f64),
                        structural_leak_rate: (c.struct_total > 0)
                            .then(|| c.struct_leaks as f64 / c.struct_total as f64),
                        abstention_accuracy: (c.abst_total > 0)
                            .then(|| c.abst_correct as f64 / c.abst_total as f64),
                    },
                )
            })
            .collect();

        SuiteMetrics {
            suite: suite.into(),
            split: split.into(),
            source_mode: source_mode.into(),
            queries: self.queries,
            hit_at_1: self.hit1 as f64 / denom,
            hit_at_5: self.hit5 as f64 / denom,
            found_at_8: self.found8 as f64 / denom,
            mrr: self.rr_sum / denom,
            median_chars,
            abstention_cases: self.abst_total,
            abstention_accuracy: (self.abst_total > 0)
                .then(|| self.abst_correct as f64 / self.abst_total as f64),
            governance_cases: self.gov_total,
            forbidden_leak_rate: (self.gov_total > 0)
                .then(|| self.gov_leaks as f64 / self.gov_total as f64),
            structural_leak_rate: (self.struct_total > 0)
                .then(|| self.struct_leaks as f64 / self.struct_total as f64),
            elapsed_ms,
            categories,
            notes,
        }
    }
}

/// Truncates a UTF-8 string cleanly on char boundaries so huge coding-agent tool outputs
/// don't explode per-record length or `median_chars`.
pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut iter = text.chars();
    let collected: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}

/// Splits long transcript messages into overlapping char windows so mid-message answers
/// remain indexable without inflating returned snippet size.
pub(crate) fn chunk_message_text(text: &str, max_chars: usize, stride_chars: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return vec![text.to_owned()];
    }
    let step = stride_chars.max(1);
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        let end = (start + max_chars).min(chars.len());
        let chunk: String = chars[start..end].iter().collect();
        if !chunk.trim().is_empty() {
            chunks.push(chunk);
        }
        if end == chars.len() || chunks.len() >= 8 {
            break;
        }
        start += step;
    }
    chunks
}

pub(crate) fn resolve_suite_path(root: &Path, candidates: &[&str]) -> Option<PathBuf> {
    for rel in candidates {
        let p = if rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        if p.exists() {
            return Some(p);
        }
    }
    None
}

/// Runs the selected Memory v2 benchmark suites and returns a structured report.
pub async fn run_memory_benchmarks(
    config: MemoryBenchConfig,
) -> Result<MemoryBenchReport, MemoryEvalError> {
    let started = Instant::now();
    let scratch_embed_root = tempfile::tempdir()?;
    let eval_cfg = config.to_eval_config();
    let embedder = SharedEvalEmbedder::load(scratch_embed_root.path(), &eval_cfg)
        .map_err(MemoryEvalError::Setup)?;
    let active_embedding_model = embedder.active_model_id();

    let mut suites = Vec::new();
    for suite in config.suite.expand() {
        let mut results = match suite {
            MemoryBenchSuite::RecallEval => p0::run_recall_eval(&config, &embedder).await?,
            MemoryBenchSuite::LongMemEval => p0::run_longmemeval(&config, &embedder).await?,
            MemoryBenchSuite::TimlMemBench => p0::run_timlmembench(&config, &embedder).await?,
            MemoryBenchSuite::Locomo => p1::run_locomo(&config, &embedder).await?,
            MemoryBenchSuite::Perltqa => p1::run_perltqa(&config, &embedder).await?,
            MemoryBenchSuite::GroupAssist => p1::run_groupassist(&config, &embedder).await?,
            MemoryBenchSuite::PalBench => p1::run_pal_bench(&config, &embedder).await?,
            MemoryBenchSuite::All | MemoryBenchSuite::P0 | MemoryBenchSuite::P1 => Vec::new(),
        };
        suites.append(&mut results);
    }

    Ok(MemoryBenchReport {
        embedding_mode: config.embedding_mode,
        active_embedding_model,
        apply_gate: config.apply_gate,
        cov_threshold: config.cov_threshold,
        idf_floor: config.idf_floor,
        vec_threshold_override: config.vec_threshold_override,
        total_elapsed_ms: started.elapsed().as_millis() as u64,
        suites,
    })
}
