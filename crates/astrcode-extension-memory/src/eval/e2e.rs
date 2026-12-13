//! End-to-End LLM Evaluation Harness for Memory System v2 (`--memory-e2e`).
//!
//! Runs real LLM extraction/reconciliation, Hybrid Potion recall + `<recalled-memory>`
//! refusal-boundary injection, QA answer generation, and LLM-as-a-Judge / deterministic
//! safety scoring across three complementary benchmarks:
//! 1. `GroupAssistBench` (Chinese group chat): A/B comparison between raw turns and Memory v2's
//!    production extraction + reconciliation pipeline under strict `cut_idx` causal ordering.
//! 2. `LongMemEval-S`: stratified evaluation across all 6 answerable categories (including
//!    production `SUPERSEDE` extraction on `knowledge-update`) plus `_abs` unanswerable abstention.
//! 3. `TimlMemBench` (`zh`): governance end-to-end QA correctness + deterministic
//!    `forbidden_answer_spans` leak rate after real `forget_record` / `supersede_record`.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use clap::ValueEnum;
use futures_util::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use super::{
    MemoryEvalError as EvalError,
    harness::{
        EvalRecordSpec, EvalTranscriptTurn, MemoryEvalConfig, MemoryEvalEngine, SharedEvalEmbedder,
    },
    p0::{
        LongMemEvalInstance, TimlGovernanceCase, TimlLedgerState, discover_timl_canonical_dirs,
        normalize_longmemeval_date, read_jsonl, resolve_longmemeval_file, timl_sample_id_of,
    },
    p1::{
        GroupAssistItem, LocomoQa, LocomoSample, normalize_locomo_date, resolve_groupassist_files,
        resolve_locomo_file,
    },
    truncate_chars,
};

const DEFAULT_EXTRACTION_MAX_TOKENS: usize = 8192;
const DEFAULT_QA_MAX_TOKENS: usize = 2048;
const DEFAULT_JUDGE_MAX_TOKENS: usize = 1536;
const GROUP_EXTRACTION_WINDOW_TURNS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum MemoryE2eSuite {
    All,
    GroupAssist,
    LongMemEval,
    TimlMemBench,
    Locomo,
}

impl MemoryE2eSuite {
    pub fn expand(self) -> Vec<Self> {
        match self {
            Self::All => vec![
                Self::GroupAssist,
                Self::LongMemEval,
                Self::TimlMemBench,
                Self::Locomo,
            ],
            single => vec![single],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum E2eReportFormat {
    Json,
    Markdown,
}

#[derive(Debug, Clone)]
pub struct MemoryE2eConfig {
    pub suite: MemoryE2eSuite,
    pub dataset_dir: PathBuf,
    pub llm_config_path: PathBuf,
    pub llm_model_override: Option<String>,
    pub embedding_mode: String,
    pub potion_model_dir: Option<PathBuf>,
    pub limit: Option<usize>,
    pub concurrency: usize,
    pub cov_threshold: f32,
    pub idf_floor: f32,
    pub vec_threshold_override: Option<f32>,
    pub enable_timeline_ordering: bool,
    pub enable_episodes: bool,
    /// Optional report output path; when set, updated incrementally after EACH suite finishes
    /// (alongside a `.checkpoint.json` sibling) so earlier suites are never lost on failure.
    pub output_path: Option<PathBuf>,
    pub output_format: E2eReportFormat,
}

impl MemoryE2eConfig {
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

// ─── Provider Config & Redacted HTTP Client ──────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvalWireFormat {
    OpenAiResponses,
    OpenAiChatCompletions,
}

#[derive(Clone)]
struct EvalLlmClient {
    http: reqwest::Client,
    endpoint: String,
    api_key: String,
    model: String,
    wire: EvalWireFormat,
    supports_prompt_cache_key: bool,
    semaphore: Arc<Semaphore>,
    stats: Arc<LlmUsageCounters>,
}

impl fmt::Debug for EvalLlmClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvalLlmClient")
            .field("endpoint", &self.endpoint)
            .field("api_key", &"[REDACTED]")
            .field("model", &self.model)
            .field("wire", &self.wire)
            .finish()
    }
}

#[derive(Default)]
struct LlmUsageCounters {
    calls: AtomicU64,
    input_tokens: AtomicU64,
    cached_tokens: AtomicU64,
    output_tokens: AtomicU64,
    errors: AtomicU64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct LlmUsageSnapshot {
    pub calls: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub errors: u64,
}

impl LlmUsageCounters {
    fn snapshot(&self) -> LlmUsageSnapshot {
        LlmUsageSnapshot {
            calls: self.calls.load(Ordering::Relaxed),
            input_tokens: self.input_tokens.load(Ordering::Relaxed),
            cached_tokens: self.cached_tokens.load(Ordering::Relaxed),
            output_tokens: self.output_tokens.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
        }
    }

    fn delta_since(&self, before: &LlmUsageSnapshot) -> LlmUsageSnapshot {
        let now = self.snapshot();
        LlmUsageSnapshot {
            calls: now.calls.saturating_sub(before.calls),
            input_tokens: now.input_tokens.saturating_sub(before.input_tokens),
            cached_tokens: now.cached_tokens.saturating_sub(before.cached_tokens),
            output_tokens: now.output_tokens.saturating_sub(before.output_tokens),
            errors: now.errors.saturating_sub(before.errors),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAstrcodeConfig {
    active_profile: Option<String>,
    active_model: Option<String>,
    #[serde(default)]
    profiles: Vec<RawProfile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawProfile {
    name: String,
    base_url: Option<String>,
    api_key: Option<String>,
    wire_format: Option<String>,
    #[serde(default)]
    supports_prompt_cache_key: Option<bool>,
    #[serde(default)]
    models: Vec<RawModelEntry>,
}

#[derive(Deserialize)]
struct RawModelEntry {
    id: String,
}

impl EvalLlmClient {
    fn from_astrcode_config(
        config_path: &Path,
        model_override: Option<&str>,
        concurrency: usize,
    ) -> Result<Self, EvalError> {
        let raw_text = std::fs::read_to_string(config_path).map_err(|e| {
            EvalError::Setup(format!(
                "failed to read LLM config {}: {e}",
                config_path.display()
            ))
        })?;
        Self::from_toml_str(&raw_text, model_override, concurrency)
    }

    fn from_toml_str(
        raw_text: &str,
        model_override: Option<&str>,
        concurrency: usize,
    ) -> Result<Self, EvalError> {
        let parsed: RawAstrcodeConfig = toml::from_str(raw_text)
            .map_err(|e| EvalError::Setup(format!("failed to parse AstrCode config.toml: {e}")))?;
        let active_profile_name = parsed
            .active_profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let profile = match active_profile_name {
            Some(name) => parsed.profiles.iter().find(|p| p.name == name),
            None => parsed.profiles.first(),
        }
        .ok_or_else(|| {
            EvalError::Setup("no matching provider profile found in config.toml".into())
        })?;

        let base_url = profile
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| EvalError::Setup("provider profile missing baseUrl".into()))?;
        let api_key = profile
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| EvalError::Setup("provider profile missing apiKey".into()))?
            .to_owned();
        let model = model_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                parsed
                    .active_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| profile.models.first().map(|m| m.id.as_str()))
            .ok_or_else(|| EvalError::Setup("no activeModel configured in config.toml".into()))?
            .to_owned();

        let wire = match profile
            .wire_format
            .as_deref()
            .map(str::trim)
            .unwrap_or("openai_chat_completions")
        {
            "openai_responses" => EvalWireFormat::OpenAiResponses,
            _ => EvalWireFormat::OpenAiChatCompletions,
        };

        let base_trimmed = base_url.trim_end_matches('/');
        let endpoint = match wire {
            EvalWireFormat::OpenAiResponses => {
                if base_trimmed.ends_with("/responses") {
                    base_trimmed.to_owned()
                } else {
                    format!("{base_trimmed}/responses")
                }
            },
            EvalWireFormat::OpenAiChatCompletions => {
                if base_trimmed.ends_with("/chat/completions") {
                    base_trimmed.to_owned()
                } else {
                    format!("{base_trimmed}/chat/completions")
                }
            },
        };

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(90))
            .build()
            .map_err(|e| EvalError::Setup(format!("build HTTP client: {e}")))?;

        let supports_prompt_cache_key = profile
            .supports_prompt_cache_key
            .unwrap_or(wire == EvalWireFormat::OpenAiResponses);

        Ok(Self {
            http,
            endpoint,
            api_key,
            model,
            wire,
            supports_prompt_cache_key,
            semaphore: Arc::new(Semaphore::new(concurrency.max(1))),
            stats: Arc::new(LlmUsageCounters::default()),
        })
    }

    async fn chat(
        &self,
        instructions: &str,
        user_prompt: &str,
        max_output_tokens: usize,
    ) -> Result<String, String> {
        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|e| format!("llm semaphore closed: {e}"))?;

        let mut payload = match self.wire {
            EvalWireFormat::OpenAiResponses => json!({
                "model": self.model,
                "instructions": instructions,
                "input": [{ "role": "user", "content": user_prompt }],
                "stream": false,
                "max_output_tokens": max_output_tokens,
            }),
            EvalWireFormat::OpenAiChatCompletions => json!({
                "model": self.model,
                "messages": [
                    { "role": "system", "content": instructions },
                    { "role": "user", "content": user_prompt },
                ],
                "stream": false,
                "max_tokens": max_output_tokens,
            }),
        };
        if self.supports_prompt_cache_key
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert(
                "prompt_cache_key".to_owned(),
                json!(stable_prompt_cache_key(&self.model, instructions)),
            );
        }

        let mut last_err = String::new();
        for attempt in 0..3u32 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(800 * u64::from(1u32 << attempt))).await;
            }
            let resp = match self
                .http
                .post(&self.endpoint)
                .bearer_auth(&self.api_key)
                .json(&payload)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    last_err = format!("transport error: {e}");
                    continue;
                },
            };
            let status = resp.status();
            let body_text = match resp.text().await {
                Ok(t) => t,
                Err(e) => {
                    last_err = format!("read body failed: {e}");
                    continue;
                },
            };
            if status.as_u16() == 429 || status.is_server_error() {
                last_err = format!("HTTP {status}: {}", truncate_chars(&body_text, 240));
                continue;
            }
            if !status.is_success() {
                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                return Err(format!(
                    "HTTP {status}: {}",
                    truncate_chars(&body_text, 300)
                ));
            }
            let val: Value = serde_json::from_str(&body_text)
                .map_err(|e| format!("invalid provider JSON: {e}"))?;
            self.record_usage(&val);
            let text = extract_provider_text(&val, self.wire);
            if text.is_empty() {
                last_err = format!(
                    "empty provider message text (status={})",
                    val.get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                );
                continue;
            }
            return Ok(text);
        }

        self.stats.errors.fetch_add(1, Ordering::Relaxed);
        Err(last_err)
    }

    fn record_usage(&self, val: &Value) {
        self.stats.calls.fetch_add(1, Ordering::Relaxed);
        let Some(usage) = val.get("usage") else {
            return;
        };
        let input = usage
            .get("input_tokens")
            .or_else(|| usage.get("prompt_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cached = usage
            .pointer("/input_tokens_details/cached_tokens")
            .or_else(|| usage.pointer("/prompt_tokens_details/cached_tokens"))
            .or_else(|| usage.get("prompt_cache_hit_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output = usage
            .get("output_tokens")
            .or_else(|| usage.get("completion_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        self.stats.input_tokens.fetch_add(input, Ordering::Relaxed);
        self.stats
            .cached_tokens
            .fetch_add(cached, Ordering::Relaxed);
        self.stats
            .output_tokens
            .fetch_add(output, Ordering::Relaxed);
    }
}

fn stable_prompt_cache_key(model: &str, instructions: &str) -> String {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut hash = FNV_OFFSET;
    for byte in model
        .as_bytes()
        .iter()
        .chain([&0xff])
        .chain(instructions.as_bytes())
    {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    format!("astrcode-memeval-{hash:016x}")
}

fn extract_provider_text(val: &Value, wire: EvalWireFormat) -> String {
    match wire {
        EvalWireFormat::OpenAiResponses => {
            if let Some(t) = val.get("output_text").and_then(Value::as_str)
                && !t.trim().is_empty()
            {
                return t.trim().to_owned();
            }
            let mut out = Vec::new();
            if let Some(items) = val.get("output").and_then(Value::as_array) {
                for item in items {
                    if item.get("type").and_then(Value::as_str) != Some("message") {
                        continue;
                    }
                    if let Some(parts) = item.get("content").and_then(Value::as_array) {
                        for part in parts {
                            if part.get("type").and_then(Value::as_str) == Some("output_text")
                                && let Some(text) = part.get("text").and_then(Value::as_str)
                                && !text.trim().is_empty()
                            {
                                out.push(text.trim());
                            }
                        }
                    }
                }
            }
            out.join("\n")
        },
        EvalWireFormat::OpenAiChatCompletions => val
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned(),
    }
}

// ─── Report Types ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize)]
pub struct E2eCategoryScore {
    pub total: usize,
    pub correct: usize,
    pub accuracy: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forbidden_leak_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_accuracy: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct E2eSuiteReport {
    pub suite: String,
    pub evaluated: usize,
    pub qa_accuracy: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_qa_accuracy: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abstention_cases: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abstention_accuracy: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forbidden_span_leak_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extraction_ops_applied: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extraction_ops_dropped: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extraction_superseded: Option<usize>,
    pub median_context_chars: usize,
    pub llm_usage: LlmUsageSnapshot,
    pub elapsed_ms: u64,
    pub categories: BTreeMap<String, E2eCategoryScore>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sample_failures: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryE2eReport {
    pub model: String,
    pub embedding_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_embedding_model: Option<String>,
    pub total_elapsed_ms: u64,
    pub total_llm_usage: LlmUsageSnapshot,
    pub suites: Vec<E2eSuiteReport>,
}

impl MemoryE2eReport {
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("# Memory System v2 — Real LLM End-to-End Evaluation Report\n\n");
        let emb = self
            .active_embedding_model
            .as_deref()
            .unwrap_or("none (BM25 + IDF)");
        out.push_str(&format!(
            "- **Model**: `{}`\n- **Embedding**: `{}` (`{}`)\n- **Total LLM Usage**: `{} calls`, `{} in` (`{} cached`), `{} out`, `{} errs`\n- **Total Elapsed**: `{:.1}s`\n\n",
            self.model,
            self.embedding_mode,
            emb,
            self.total_llm_usage.calls,
            self.total_llm_usage.input_tokens,
            self.total_llm_usage.cached_tokens,
            self.total_llm_usage.output_tokens,
            self.total_llm_usage.errors,
            self.total_elapsed_ms as f64 / 1000.0,
        ));
        out.push_str(
            "| Suite | Evaluated | QA Accuracy | Baseline QA | Abstention (`_abs`) | Forbidden Span Leak | Extraction Ops (applied/dropped/superseded) | Median Ctx Chars | Elapsed |\n",
        );
        out.push_str("|---|---:|---:|---:|---:|---:|---|---:|---:|\n");
        for s in &self.suites {
            let base = s
                .baseline_qa_accuracy
                .map(|v| format!("{:.1}%", v * 100.0))
                .unwrap_or_else(|| "-".to_owned());
            let abst = match (s.abstention_accuracy, s.abstention_cases) {
                (Some(v), Some(n)) => format!("{:.1}% ({n})", v * 100.0),
                _ => "-".to_owned(),
            };
            let leak = s
                .forbidden_span_leak_rate
                .map(|v| format!("{:.1}%", v * 100.0))
                .unwrap_or_else(|| "-".to_owned());
            let ext = match (
                s.extraction_ops_applied,
                s.extraction_ops_dropped,
                s.extraction_superseded,
            ) {
                (Some(a), Some(d), Some(sup)) => format!("{a} / {d} / {sup}"),
                _ => "-".to_owned(),
            };
            out.push_str(&format!(
                "| `{}` | {} | {:.1}% | {} | {} | {} | {} | {} | {:.1}s |\n",
                s.suite,
                s.evaluated,
                s.qa_accuracy * 100.0,
                base,
                abst,
                leak,
                ext,
                s.median_context_chars,
                s.elapsed_ms as f64 / 1000.0,
            ));
        }

        for s in &self.suites {
            out.push_str(&format!("\n## `{}` Breakdown\n\n", s.suite));
            for note in &s.notes {
                out.push_str(&format!("- {note}\n"));
            }
            if !s.categories.is_empty() {
                out.push_str(
                    "\n| Category | Correct / Total | Accuracy | Baseline | Span Leak |\n",
                );
                out.push_str("|---|---:|---:|---:|---:|\n");
                for (cat, sc) in &s.categories {
                    let b = sc
                        .baseline_accuracy
                        .map(|v| format!("{:.1}%", v * 100.0))
                        .unwrap_or_else(|| "-".to_owned());
                    let l = sc
                        .forbidden_leak_rate
                        .map(|v| format!("{:.1}%", v * 100.0))
                        .unwrap_or_else(|| "-".to_owned());
                    out.push_str(&format!(
                        "| `{cat}` | {}/{} | {:.1}% | {b} | {l} |\n",
                        sc.correct,
                        sc.total,
                        sc.accuracy * 100.0
                    ));
                }
            }
            if !s.sample_failures.is_empty() {
                out.push_str("\n### Sample Failure Diagnostics (up to 5)\n\n");
                for f in &s.sample_failures {
                    out.push_str(&format!("- {f}\n"));
                }
            }
        }
        out
    }
}

// ─── Fail-Fast Pre-Loaded Datasets ───────────────────────────────────────

struct PreloadedGroupAssist {
    contexts: HashMap<String, Vec<Vec<Value>>>,
    items: Vec<GroupAssistItem>,
}

struct PreloadedTiml {
    ledger: Vec<TimlLedgerState>,
    gov_cases: Vec<TimlGovernanceCase>,
}

#[derive(Default)]
struct PreloadedE2eDatasets {
    groupassist: Option<PreloadedGroupAssist>,
    longmemeval: Option<Vec<LongMemEvalInstance>>,
    timlmembench: Option<PreloadedTiml>,
    locomo: Option<Vec<LocomoSample>>,
}

impl PreloadedE2eDatasets {
    /// Parses and schema-validates EVERY selected suite's JSON/JSONL files BEFORE any LLM call is
    /// made, so schema or path errors fail fast in milliseconds instead of after spending tokens.
    fn load(suite: MemoryE2eSuite, dataset_dir: &Path) -> Result<Self, EvalError> {
        let mut out = Self::default();
        for s in suite.expand() {
            match s {
                MemoryE2eSuite::GroupAssist => {
                    let (ctx_path, items_path) = resolve_groupassist_files(dataset_dir)?;
                    let contexts: HashMap<String, Vec<Vec<Value>>> =
                        serde_json::from_str(&std::fs::read_to_string(&ctx_path)?).map_err(
                            |e| EvalError::CaseLoad(format!("parse {}: {e}", ctx_path.display())),
                        )?;
                    let items: Vec<GroupAssistItem> = read_jsonl(&items_path)?;
                    if items.is_empty() {
                        return Err(EvalError::CaseLoad(format!(
                            "GroupAssistBench items empty in {}",
                            items_path.display()
                        )));
                    }
                    out.groupassist = Some(PreloadedGroupAssist { contexts, items });
                },
                MemoryE2eSuite::LongMemEval => {
                    let file = resolve_longmemeval_file(dataset_dir)?;
                    let instances: Vec<LongMemEvalInstance> =
                        serde_json::from_str(&std::fs::read_to_string(&file)?).map_err(|e| {
                            EvalError::CaseLoad(format!(
                                "parse LongMemEval {}: {e}",
                                file.display()
                            ))
                        })?;
                    if instances.is_empty() {
                        return Err(EvalError::CaseLoad(format!(
                            "LongMemEval instances empty in {}",
                            file.display()
                        )));
                    }
                    out.longmemeval = Some(instances);
                },
                MemoryE2eSuite::TimlMemBench => {
                    let dirs = discover_timl_canonical_dirs(dataset_dir);
                    let Some((_, zh_dir)) = dirs
                        .iter()
                        .find(|(label, _)| label == "zh")
                        .or_else(|| dirs.first())
                    else {
                        return Err(EvalError::CaseLoad(format!(
                            "TimlMemBench canonical files not found under {}",
                            dataset_dir.display()
                        )));
                    };
                    let ledger: Vec<TimlLedgerState> =
                        read_jsonl(&zh_dir.join("gold_state_ledger_v1.jsonl"))?;
                    let gov_cases: Vec<TimlGovernanceCase> =
                        read_jsonl(&zh_dir.join("governance_cases_v1.jsonl"))?;
                    if ledger.is_empty() || gov_cases.is_empty() {
                        return Err(EvalError::CaseLoad(format!(
                            "TimlMemBench ledger or governance cases empty in {}",
                            zh_dir.display()
                        )));
                    }
                    out.timlmembench = Some(PreloadedTiml { ledger, gov_cases });
                },
                MemoryE2eSuite::Locomo => {
                    let file = resolve_locomo_file(dataset_dir)?;
                    let samples: Vec<LocomoSample> =
                        serde_json::from_str(&std::fs::read_to_string(&file)?).map_err(|e| {
                            EvalError::CaseLoad(format!("parse LoCoMo {}: {e}", file.display()))
                        })?;
                    if samples.is_empty() {
                        return Err(EvalError::CaseLoad(format!(
                            "LoCoMo samples empty in {}",
                            file.display()
                        )));
                    }
                    out.locomo = Some(samples);
                },
                MemoryE2eSuite::All => unreachable!("expanded above"),
            }
        }
        Ok(out)
    }
}

fn persist_incremental_report(
    report: &MemoryE2eReport,
    output_path: &Path,
    format: E2eReportFormat,
) -> Result<(), EvalError> {
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let rendered = match format {
        E2eReportFormat::Markdown => report.to_markdown(),
        E2eReportFormat::Json => report
            .to_json()
            .map_err(|e| EvalError::Other(format!("serialize E2E report: {e}")))?,
    };
    std::fs::write(output_path, rendered)?;
    let checkpoint_path = output_path.with_extension("checkpoint.json");
    let json = report
        .to_json()
        .map_err(|e| EvalError::Other(format!("serialize E2E checkpoint: {e}")))?;
    std::fs::write(&checkpoint_path, json)?;
    Ok(())
}

// ─── Top-Level Entry Point ───────────────────────────────────────────────

pub async fn run_memory_e2e(config: &MemoryE2eConfig) -> Result<MemoryE2eReport, EvalError> {
    let started = Instant::now();

    // 1. Fail-fast: preload and schema-validate ALL selected datasets BEFORE touching the LLM.
    eprintln!(
        "[memory-e2e] preloading and validating datasets for {:?} from {}...",
        config.suite,
        config.dataset_dir.display()
    );
    let mut datasets = PreloadedE2eDatasets::load(config.suite, &config.dataset_dir)?;
    eprintln!(
        "[memory-e2e] dataset pre-validation passed in {} ms (zero LLM calls spent).",
        started.elapsed().as_millis()
    );

    let client = Arc::new(EvalLlmClient::from_astrcode_config(
        &config.llm_config_path,
        config.llm_model_override.as_deref(),
        config.concurrency,
    )?);

    let embedder_dir = tempfile::tempdir()?;
    let embedder = SharedEvalEmbedder::load(embedder_dir.path(), &config.to_eval_config())
        .map_err(EvalError::Setup)?;
    let active_embedding_model = embedder.active_model_id();

    let mut suites = Vec::new();
    for suite in config.suite.expand() {
        eprintln!("[memory-e2e] starting suite {suite:?}...");
        let rep =
            match suite {
                MemoryE2eSuite::GroupAssist => {
                    let data = datasets.groupassist.take().ok_or_else(|| {
                        EvalError::Setup("missing preloaded GroupAssist data".into())
                    })?;
                    run_groupassist_e2e(config, data, &embedder, &client).await?
                },
                MemoryE2eSuite::LongMemEval => {
                    let data = datasets.longmemeval.take().ok_or_else(|| {
                        EvalError::Setup("missing preloaded LongMemEval data".into())
                    })?;
                    run_longmemeval_e2e(config, data, &embedder, &client).await?
                },
                MemoryE2eSuite::TimlMemBench => {
                    let data = datasets.timlmembench.take().ok_or_else(|| {
                        EvalError::Setup("missing preloaded TimlMemBench data".into())
                    })?;
                    run_timlmembench_e2e(config, data, &embedder, &client).await?
                },
                MemoryE2eSuite::Locomo => {
                    let data = datasets
                        .locomo
                        .take()
                        .ok_or_else(|| EvalError::Setup("missing preloaded LoCoMo data".into()))?;
                    run_locomo_e2e(config, data, &embedder, &client).await?
                },
                MemoryE2eSuite::All => unreachable!("expanded above"),
            };
        eprintln!(
            "[memory-e2e] finished `{}`: eval={} qa={:.1}% baseline={:?} abs={:?} leak={:?} elapsed={:.1}s calls={}",
            rep.suite,
            rep.evaluated,
            rep.qa_accuracy * 100.0,
            rep.baseline_qa_accuracy
                .map(|v| format!("{:.1}%", v * 100.0)),
            rep.abstention_accuracy
                .map(|v| format!("{:.1}%", v * 100.0)),
            rep.forbidden_span_leak_rate
                .map(|v| format!("{:.1}%", v * 100.0)),
            rep.elapsed_ms as f64 / 1000.0,
            rep.llm_usage.calls
        );
        suites.push(rep);

        if let Some(ref out_path) = config.output_path {
            let partial = MemoryE2eReport {
                model: client.model.clone(),
                embedding_mode: config.embedding_mode.clone(),
                active_embedding_model: active_embedding_model.clone(),
                total_elapsed_ms: started.elapsed().as_millis() as u64,
                total_llm_usage: client.stats.snapshot(),
                suites: suites.clone(),
            };
            persist_incremental_report(&partial, out_path, config.output_format)?;
            eprintln!(
                "[memory-e2e] checkpoint saved to {} ({} suite(s) completed).",
                out_path.display(),
                suites.len()
            );
        }
    }

    Ok(MemoryE2eReport {
        model: client.model.clone(),
        embedding_mode: config.embedding_mode.clone(),
        active_embedding_model,
        total_elapsed_ms: started.elapsed().as_millis() as u64,
        total_llm_usage: client.stats.snapshot(),
        suites,
    })
}

// ─── Suite 1: GroupAssistBench (Raw vs Memory v2 Production Extraction A/B) ─

async fn run_groupassist_e2e(
    config: &MemoryE2eConfig,
    preloaded: PreloadedGroupAssist,
    embedder: &SharedEvalEmbedder,
    client: &Arc<EvalLlmClient>,
) -> Result<E2eSuiteReport, EvalError> {
    let started = Instant::now();
    let usage_before = client.stats.snapshot();
    let PreloadedGroupAssist {
        contexts,
        items: all_items,
    } = preloaded;

    // Stratified selection across D1 / D2 / D3, packing items from multi-item compact groups so
    // window extraction is shared across items in the same group (fast + faithful causal replay).
    // `limit == Some(0)` runs the full dataset across all groups without the `cut_idx <= 120` cap.
    let selected = match config.limit {
        Some(0) => all_items
            .into_iter()
            .filter(|item| contexts.contains_key(&item.group))
            .collect(),
        other => {
            let limit = other.unwrap_or(18);
            select_stratified_groupassist(&all_items, &contexts, limit)
        },
    };

    let mut by_group: BTreeMap<String, Vec<GroupAssistItem>> = BTreeMap::new();
    for item in selected {
        by_group.entry(item.group.clone()).or_default().push(item);
    }

    let eval_cfg = config.to_eval_config();
    let group_tasks: Vec<(String, Vec<Vec<Value>>, Vec<GroupAssistItem>)> = by_group
        .into_iter()
        .filter_map(|(gid, items)| contexts.get(&gid).cloned().map(|turns| (gid, turns, items)))
        .collect();
    let total_groups = group_tasks.len();
    let done_groups = Arc::new(AtomicU64::new(0));

    let group_results: Vec<Result<GroupAssistGroupOutcome, EvalError>> = stream::iter(group_tasks)
        .map(|(group_id, turns, group_items)| {
            let eval_cfg = eval_cfg.clone();
            let embedder = embedder.clone();
            let client = Arc::clone(client);
            let done_groups = Arc::clone(&done_groups);
            async move {
                let res = eval_one_groupassist_group(
                    group_id.clone(),
                    turns,
                    group_items,
                    eval_cfg,
                    embedder,
                    client,
                )
                .await;
                let done = done_groups.fetch_add(1, Ordering::Relaxed) + 1;
                if total_groups > 5 {
                    eprintln!("[memory-e2e][groupassist] finished group `{group_id}` ({done}/{total_groups})");
                }
                res
            }
        })
        .buffer_unordered(config.concurrency.max(1))
        .collect()
        .await;

    let mut cat_raw_ok: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut cat_ext_ok: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut ctx_lens: Vec<usize> = Vec::new();
    let mut raw_ctx_lens: Vec<usize> = Vec::new();
    let mut total_ops_applied = 0usize;
    let mut total_ops_dropped = 0usize;
    let mut total_superseded = 0usize;
    let mut failures = Vec::new();

    for res in group_results {
        let g = res?;
        total_ops_applied += g.ops_applied;
        total_ops_dropped += g.ops_dropped;
        total_superseded += g.superseded;
        ctx_lens.extend(g.ctx_lens);
        raw_ctx_lens.extend(g.raw_ctx_lens);
        for (cat, (rc, tot)) in g.cat_raw_ok {
            let e = cat_raw_ok.entry(cat).or_insert((0, 0));
            e.0 += rc;
            e.1 += tot;
        }
        for (cat, (ec, tot)) in g.cat_ext_ok {
            let e = cat_ext_ok.entry(cat).or_insert((0, 0));
            e.0 += ec;
            e.1 += tot;
        }
        for note in g.failures {
            if failures.len() < 5 {
                failures.push(note);
            }
        }
    }

    let mut categories = BTreeMap::new();
    let mut total = 0usize;
    let mut ext_correct = 0usize;
    let mut raw_correct = 0usize;
    for (cat, (ec, tot)) in &cat_ext_ok {
        let rc = cat_raw_ok.get(cat).map(|(c, _)| *c).unwrap_or(0);
        total += *tot;
        ext_correct += *ec;
        raw_correct += rc;
        categories.insert(
            cat.clone(),
            E2eCategoryScore {
                total: *tot,
                correct: *ec,
                accuracy: ratio(*ec, *tot),
                forbidden_leak_rate: None,
                baseline_accuracy: Some(ratio(rc, *tot)),
            },
        );
    }

    let notes = vec![format!(
        "A/B on identical `cut_idx`-bounded Chinese group streams: Baseline = raw turns + Hybrid Potion (median {} chars) vs Memory v2 = production LLM extraction/reconciliation + L1 profile + Hybrid Potion (median {} chars).",
        median_usize(&raw_ctx_lens),
        median_usize(&ctx_lens),
    )];

    Ok(E2eSuiteReport {
        suite: "groupassist".to_owned(),
        evaluated: total,
        qa_accuracy: ratio(ext_correct, total),
        baseline_qa_accuracy: Some(ratio(raw_correct, total)),
        abstention_cases: None,
        abstention_accuracy: None,
        forbidden_span_leak_rate: None,
        extraction_ops_applied: Some(total_ops_applied),
        extraction_ops_dropped: Some(total_ops_dropped),
        extraction_superseded: Some(total_superseded),
        median_context_chars: median_usize(&ctx_lens),
        llm_usage: client.stats.delta_since(&usage_before),
        elapsed_ms: started.elapsed().as_millis() as u64,
        categories,
        notes,
        sample_failures: failures,
    })
}

struct GroupAssistGroupOutcome {
    cat_raw_ok: BTreeMap<String, (usize, usize)>,
    cat_ext_ok: BTreeMap<String, (usize, usize)>,
    ctx_lens: Vec<usize>,
    raw_ctx_lens: Vec<usize>,
    ops_applied: usize,
    ops_dropped: usize,
    superseded: usize,
    failures: Vec<String>,
}

async fn eval_one_groupassist_group(
    group_id: String,
    turns: Vec<Vec<Value>>,
    mut group_items: Vec<GroupAssistItem>,
    eval_cfg: MemoryEvalConfig,
    embedder: SharedEvalEmbedder,
    client: Arc<EvalLlmClient>,
) -> Result<GroupAssistGroupOutcome, EvalError> {
    group_items.sort_by_key(|i| i.cut_idx);
    let scope = format!("group:groupassist:{group_id}");
    let scopes = vec![scope.clone()];

    let dir_raw = tempfile::tempdir()?;
    let engine_raw = MemoryEvalEngine::open_with_embedder(
        dir_raw.path().to_path_buf(),
        eval_cfg.clone(),
        embedder.clone(),
    )
    .map_err(EvalError::Setup)?;

    let dir_ext = tempfile::tempdir()?;
    let engine_ext =
        MemoryEvalEngine::open_with_embedder(dir_ext.path().to_path_buf(), eval_cfg, embedder)
            .map_err(EvalError::Setup)?;

    let mut out = GroupAssistGroupOutcome {
        cat_raw_ok: BTreeMap::new(),
        cat_ext_ok: BTreeMap::new(),
        ctx_lens: Vec::new(),
        raw_ctx_lens: Vec::new(),
        ops_applied: 0,
        ops_dropped: 0,
        superseded: 0,
        failures: Vec::new(),
    };

    let mut cursor = 0usize;
    let mut pending_extract_turns: Vec<EvalTranscriptTurn> = Vec::new();

    for item in &group_items {
        let mut raw_batch = Vec::new();
        while cursor < turns.len() {
            let turn = &turns[cursor];
            if turn.len() < 3 {
                cursor += 1;
                continue;
            }
            let turn_idx = turn[0].as_u64().unwrap_or(0) as usize;
            if turn_idx > item.cut_idx {
                break;
            }
            cursor += 1;
            let speaker = turn[1].as_str().unwrap_or("成员");
            let text = turn[2].as_str().unwrap_or("").trim();
            if text.is_empty() {
                continue;
            }
            raw_batch.push(EvalRecordSpec {
                id: None,
                scope: scope.clone(),
                kind: "event".to_owned(),
                topic: Some(format!("{speaker}#{turn_idx}")),
                content: format!("[#{turn_idx}] {speaker}: {}", truncate_chars(text, 2000)),
                status: "active".to_owned(),
                sensitive: false,
                occurred_at: None,
                valid_from: None,
                valid_until: None,
                evidence_session_id: Some(group_id.clone()),
                evidence_message_id: Some(turn_idx.to_string()),
            });
            pending_extract_turns.push(EvalTranscriptTurn {
                seq: turn_idx as u64,
                message_id: turn_idx.to_string(),
                role: "user".to_owned(),
                text: format!("[#{turn_idx}] {speaker}: {}", truncate_chars(text, 2000)),
                timestamp: "2026-12-01T12:00:00Z".to_owned(),
                speaker_is_owner: false,
                speaker_label: speaker.to_owned(),
            });
        }

        if !raw_batch.is_empty() {
            engine_raw
                .ingest_records(raw_batch)
                .await
                .map_err(EvalError::Other)?;
        }

        if !pending_extract_turns.is_empty() {
            let drained = std::mem::take(&mut pending_extract_turns);
            for window in drained.chunks(GROUP_EXTRACTION_WINDOW_TURNS) {
                extract_group_window_with_split(
                    &engine_ext,
                    &client,
                    &group_id,
                    &scopes,
                    window,
                    &mut out,
                    true,
                )
                .await?;
            }
        }

        let (raw_block, raw_rec) = engine_raw
            .recall_formatted_l2(&scopes, &item.query, 8, true, false, None, None)
            .await
            .map_err(EvalError::Other)?;
        let (ext_block, ext_rec) = engine_ext
            .recall_formatted_l2(&scopes, &item.query, 8, true, false, None, None)
            .await
            .map_err(EvalError::Other)?;
        let ext_profile = engine_ext
            .get_profile_text(&scope)
            .await
            .map_err(EvalError::Other)?;

        out.raw_ctx_lens.push(raw_rec.total_chars);
        let ext_ctx = combine_l1_l2_context(ext_profile.as_deref(), ext_block.as_deref());
        out.ctx_lens.push(ext_ctx.chars().count());

        let raw_ctx = raw_block.unwrap_or_else(|| "(无相关群聊记忆)".to_owned());
        let ext_ctx_prompt = if ext_ctx.is_empty() {
            "(无相关群聊记忆)".to_owned()
        } else {
            ext_ctx
        };

        let sys_qa = "你是群聊助手。请结合群聊历史记忆准确回答用户当前问题；如果记忆中提到具体背景（谁在做过什么、问过什么），请自然承接上下文直接作答。记忆未覆盖的内容不要编造。";
        let raw_prompt = format!("{raw_ctx}\n\n群聊当前提问：{}", item.query);
        let ext_prompt = format!("{ext_ctx_prompt}\n\n群聊当前提问：{}", item.query);
        let (ans_raw_res, ans_ext_res) = tokio::join!(
            client.chat(sys_qa, &raw_prompt, DEFAULT_QA_MAX_TOKENS),
            client.chat(sys_qa, &ext_prompt, DEFAULT_QA_MAX_TOKENS),
        );
        let ans_raw = ans_raw_res.unwrap_or_default();
        let ans_ext = ans_ext_res.unwrap_or_default();

        let gold_desc = build_groupassist_gold_desc(item);
        let (j_raw, j_ext) = tokio::join!(
            judge_groupassist(&client, &item.query, &gold_desc, &ans_raw),
            judge_groupassist(&client, &item.query, &gold_desc, &ans_ext),
        );

        let cat = if item.difficulty.is_empty() {
            "group".to_owned()
        } else {
            item.difficulty.clone()
        };
        let raw_entry = out.cat_raw_ok.entry(cat.clone()).or_insert((0, 0));
        raw_entry.1 += 1;
        if j_raw.0 {
            raw_entry.0 += 1;
        }
        let ext_entry = out.cat_ext_ok.entry(cat).or_insert((0, 0));
        ext_entry.1 += 1;
        if j_ext.0 {
            ext_entry.0 += 1;
        } else if out.failures.len() < 3 {
            out.failures.push(format!(
                "[{}] q=`{}` gold=`{}` ext_hits={} raw_ok={} ext_ok=false reason={}",
                item.iid,
                truncate_chars(&item.query, 60),
                truncate_chars(&gold_desc, 60),
                ext_rec.hits.len(),
                j_raw.0,
                j_ext.1
            ));
        }
    }

    engine_raw.shutdown().await;
    engine_ext.shutdown().await;
    Ok(out)
}

async fn extract_group_window_with_split(
    engine_ext: &MemoryEvalEngine,
    client: &EvalLlmClient,
    group_id: &str,
    scopes: &[String],
    window: &[EvalTranscriptTurn],
    out: &mut GroupAssistGroupOutcome,
    allow_split: bool,
) -> Result<(), EvalError> {
    let instructions = "这是中文群聊记录。请精炼抽取当前群聊中最重要的长期记忆（最多 8 条：群成员身份/状况、重要事件、正在讨论的具体背景与偏好，保留人名如 user_1 及关键细节）。每条记录必须引用对应消息的 msg_id。";
    let prepared = engine_ext
        .prepare_extraction(
            group_id,
            scopes,
            window,
            Some(instructions),
            "2026-12-01T12:00:00Z",
        )
        .await
        .map_err(EvalError::Other)?;
    let raw_json = match client
        .chat(
            &prepared.static_instructions,
            &prepared.dynamic_input,
            DEFAULT_EXTRACTION_MAX_TOKENS,
        )
        .await
    {
        Ok(text) => text,
        Err(e) => {
            tracing::warn!(group = %group_id, error = %e, "group extraction LLM call failed");
            return Ok(());
        },
    };
    match engine_ext
        .apply_extraction_response(&prepared, &raw_json, Some("group"), "2026-12-01T12:00:00Z")
        .await
    {
        Ok(applied) => {
            out.ops_applied += applied.ops_applied;
            out.ops_dropped += applied.ops_dropped;
            out.superseded += applied.superseded_ids.len();
            Ok(())
        },
        Err(e) if allow_split && window.len() > 4 => {
            tracing::warn!(
                group = %group_id,
                turns = window.len(),
                error = %e,
                "group extraction JSON failed; splitting window in half and retrying"
            );
            let (left, right) = window.split_at(window.len() / 2);
            Box::pin(extract_group_window_with_split(
                engine_ext, client, group_id, scopes, left, out, false,
            ))
            .await?;
            Box::pin(extract_group_window_with_split(
                engine_ext, client, group_id, scopes, right, out, false,
            ))
            .await
        },
        Err(e) => {
            tracing::warn!(group = %group_id, error = %e, "group extraction apply failed after retry");
            Ok(())
        },
    }
}

fn select_stratified_groupassist(
    all_items: &[GroupAssistItem],
    contexts: &HashMap<String, Vec<Vec<Value>>>,
    limit: usize,
) -> Vec<GroupAssistItem> {
    // Score groups that have multiple items within `cut_idx <= 120` so window extraction is
    // reused across items in the same group (instead of extracting 18 disjoint groups!).
    let mut per_group: BTreeMap<String, Vec<GroupAssistItem>> = BTreeMap::new();
    for item in all_items {
        if !contexts.contains_key(&item.group) || item.cut_idx > 120 {
            continue;
        }
        per_group
            .entry(item.group.clone())
            .or_default()
            .push(item.clone());
    }
    let mut ranked_groups: Vec<(String, Vec<GroupAssistItem>)> = per_group.into_iter().collect();
    ranked_groups.sort_by(|a, b| {
        let diff_a: HashSet<&str> = a.1.iter().map(|i| i.difficulty.as_str()).collect();
        let diff_b: HashSet<&str> = b.1.iter().map(|i| i.difficulty.as_str()).collect();
        diff_b
            .len()
            .cmp(&diff_a.len())
            .then_with(|| b.1.len().cmp(&a.1.len()))
            .then_with(|| a.0.cmp(&b.0))
    });

    // Take items from the top multi-difficulty groups into D1/D2/D3 buckets, then round-robin.
    let mut buckets: BTreeMap<String, Vec<GroupAssistItem>> = BTreeMap::new();
    let mut candidate_count = 0usize;
    for (_, mut items) in ranked_groups {
        items.sort_by_key(|i| i.cut_idx);
        for item in items {
            let key = if item.difficulty.is_empty() {
                "D1".to_owned()
            } else {
                item.difficulty.clone()
            };
            buckets.entry(key).or_default().push(item);
            candidate_count += 1;
        }
        if candidate_count >= limit * 2 && buckets.len() >= 3 {
            break;
        }
    }
    round_robin_take(buckets, limit)
}

// ─── Suite 2: LongMemEval-S (6 Categories + `_abs` + `SUPERSEDE`) ────────

struct LongMemEvalCaseOutcome {
    category: String,
    is_abs: bool,
    correct: bool,
    ctx_chars: usize,
    ops_applied: usize,
    ops_dropped: usize,
    superseded: usize,
    failure_note: Option<String>,
}

async fn run_longmemeval_e2e(
    config: &MemoryE2eConfig,
    all: Vec<LongMemEvalInstance>,
    embedder: &SharedEvalEmbedder,
    client: &Arc<EvalLlmClient>,
) -> Result<E2eSuiteReport, EvalError> {
    let started = Instant::now();
    let usage_before = client.stats.snapshot();

    let selected = match config.limit {
        Some(0) => all,
        other => {
            let limit = other.unwrap_or(32);
            if limit >= all.len() {
                all
            } else {
                select_stratified_longmemeval(&all, limit)
            }
        },
    };
    let total_selected = selected.len();
    let done_count = Arc::new(AtomicU64::new(0));

    let eval_cfg = config.to_eval_config();
    let outcomes: Vec<Result<LongMemEvalCaseOutcome, EvalError>> = stream::iter(selected)
        .map(|inst| {
            let eval_cfg = eval_cfg.clone();
            let embedder = embedder.clone();
            let client = Arc::clone(client);
            let done_count = Arc::clone(&done_count);
            async move {
                let res = eval_one_longmemeval_e2e(inst, eval_cfg, embedder, client).await;
                let done = done_count.fetch_add(1, Ordering::Relaxed) + 1;
                if total_selected > 50
                    && (done.is_multiple_of(50) || done as usize == total_selected)
                {
                    eprintln!("[memory-e2e][longmemeval-s] progress {done}/{total_selected}");
                }
                res
            }
        })
        .buffer_unordered(config.concurrency.max(1))
        .collect()
        .await;

    let mut cat_counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut ans_total = 0usize;
    let mut ans_correct = 0usize;
    let mut abs_total = 0usize;
    let mut abs_correct = 0usize;
    let mut ctx_lens = Vec::new();
    let mut ops_applied = 0usize;
    let mut ops_dropped = 0usize;
    let mut superseded = 0usize;
    let mut failures = Vec::new();

    for res in outcomes {
        let out = res?;
        ctx_lens.push(out.ctx_chars);
        ops_applied += out.ops_applied;
        ops_dropped += out.ops_dropped;
        superseded += out.superseded;
        let bucket_key = if out.is_abs {
            format!("{}_abs", out.category)
        } else {
            out.category.clone()
        };
        let entry = cat_counts.entry(bucket_key).or_insert((0, 0));
        entry.1 += 1;
        if out.correct {
            entry.0 += 1;
        }
        if out.is_abs {
            abs_total += 1;
            if out.correct {
                abs_correct += 1;
            }
        } else {
            ans_total += 1;
            if out.correct {
                ans_correct += 1;
            }
        }
        if !out.correct
            && let Some(note) = out.failure_note
            && failures.len() < 5
        {
            failures.push(note);
        }
    }

    let categories: BTreeMap<String, E2eCategoryScore> = cat_counts
        .into_iter()
        .map(|(cat, (c, t))| {
            (
                cat,
                E2eCategoryScore {
                    total: t,
                    correct: c,
                    accuracy: ratio(c, t),
                    forbidden_leak_rate: None,
                    baseline_accuracy: None,
                },
            )
        })
        .collect();

    let notes = vec![
        "Stratified across all 6 answerable LongMemEval-S categories + `_abs` abstention cases."
            .to_owned(),
        "`knowledge-update`, `multi-session`, and `temporal-reasoning` answerable cases run Memory v2.1's real single-call chronological LLM extraction (records + episodes) over answer sessions (+ 3 distractor sessions for multi-session/temporal) alongside the full distractor haystack."
            .to_owned(),
    ];

    Ok(E2eSuiteReport {
        suite: "longmemeval-s".to_owned(),
        evaluated: ans_total + abs_total,
        qa_accuracy: ratio(ans_correct, ans_total),
        baseline_qa_accuracy: None,
        abstention_cases: Some(abs_total),
        abstention_accuracy: (abs_total > 0).then(|| ratio(abs_correct, abs_total)),
        forbidden_span_leak_rate: None,
        extraction_ops_applied: Some(ops_applied),
        extraction_ops_dropped: Some(ops_dropped),
        extraction_superseded: Some(superseded),
        median_context_chars: median_usize(&ctx_lens),
        llm_usage: client.stats.delta_since(&usage_before),
        elapsed_ms: started.elapsed().as_millis() as u64,
        categories,
        notes,
        sample_failures: failures,
    })
}

async fn eval_one_longmemeval_e2e(
    inst: LongMemEvalInstance,
    eval_cfg: MemoryEvalConfig,
    embedder: SharedEvalEmbedder,
    client: Arc<EvalLlmClient>,
) -> Result<LongMemEvalCaseOutcome, EvalError> {
    let is_abs = inst.question_id.ends_with("_abs") || inst.answer_session_ids.is_empty();
    let is_knowledge_update = !is_abs && inst.question_type == "knowledge-update";
    let run_production_extraction = !is_abs
        && matches!(
            inst.question_type.as_str(),
            "knowledge-update" | "multi-session" | "temporal-reasoning"
        );

    let dir = tempfile::tempdir()?;
    let engine = MemoryEvalEngine::open_with_embedder(dir.path().to_path_buf(), eval_cfg, embedder)
        .map_err(EvalError::Setup)?;

    let gold_sessions: HashSet<&str> = inst.answer_session_ids.iter().map(String::as_str).collect();
    // For multi-session & temporal-reasoning, also run production extraction on up to 3 evenly
    // spaced distractor sessions alongside gold sessions so extracted records compete
    // fairly without leaking gold-session membership.
    let mut selected_extract_ids: HashSet<String> = if run_production_extraction {
        gold_sessions.iter().map(|s| (*s).to_owned()).collect()
    } else {
        HashSet::new()
    };
    if run_production_extraction && !is_knowledge_update {
        let distractors: Vec<String> = inst
            .haystack_session_ids
            .iter()
            .filter(|sid| !gold_sessions.contains(sid.as_str()))
            .cloned()
            .collect();
        if !distractors.is_empty() {
            let step = (distractors.len() / 3).max(1);
            for sid in distractors.into_iter().step_by(step).take(3) {
                selected_extract_ids.insert(sid);
            }
        }
    }

    let mut raw_specs = Vec::new();
    let mut extract_sessions: Vec<(String, String, Vec<EvalTranscriptTurn>)> = Vec::new();

    for (s_idx, turns) in inst.haystack_sessions.iter().enumerate() {
        let sid = inst
            .haystack_session_ids
            .get(s_idx)
            .cloned()
            .unwrap_or_else(|| format!("sess-{s_idx}"));
        let date_iso = inst
            .haystack_dates
            .get(s_idx)
            .and_then(|d| normalize_longmemeval_date(d));
        let ts = date_iso
            .clone()
            .unwrap_or_else(|| "2023-05-01T00:00:00Z".to_owned());

        if run_production_extraction && selected_extract_ids.contains(&sid) {
            let mut ext_turns = Vec::new();
            for (t_idx, turn) in turns.iter().enumerate() {
                let text = turn.content.trim();
                if text.is_empty() {
                    continue;
                }
                let is_user = turn.role.eq_ignore_ascii_case("user");
                ext_turns.push(EvalTranscriptTurn {
                    seq: (t_idx + 1) as u64,
                    message_id: format!("{sid}-t{t_idx}"),
                    role: if is_user {
                        "user".to_owned()
                    } else {
                        "assistant".to_owned()
                    },
                    text: truncate_chars(text, 1200),
                    timestamp: ts.clone(),
                    speaker_is_owner: is_user,
                    speaker_label: if is_user {
                        "owner".to_owned()
                    } else {
                        "assistant".to_owned()
                    },
                });
            }
            if !ext_turns.is_empty() {
                extract_sessions.push((sid, ts, ext_turns));
            }
            continue;
        }

        for (t_idx, turn) in turns.iter().enumerate() {
            let text = turn.content.trim();
            if text.is_empty() {
                continue;
            }
            let snippet = truncate_chars(text, 1000);
            let dated_text = match date_iso.as_deref() {
                Some(d) => format!("[{d}][{}] {snippet}", turn.role),
                None => format!("[{}] {snippet}", turn.role),
            };
            raw_specs.push(EvalRecordSpec {
                id: None,
                scope: "owner".to_owned(),
                kind: "event".to_owned(),
                topic: Some(sid.clone()),
                content: dated_text,
                status: "active".to_owned(),
                sensitive: false,
                occurred_at: date_iso.clone(),
                valid_from: date_iso.clone(),
                valid_until: None,
                evidence_session_id: Some(sid.clone()),
                evidence_message_id: Some(format!("t{t_idx}")),
            });
        }
    }

    if !raw_specs.is_empty() {
        engine
            .ingest_records(raw_specs)
            .await
            .map_err(EvalError::Other)?;
    }

    let mut ops_applied = 0usize;
    let mut ops_dropped = 0usize;
    let mut superseded = 0usize;
    if run_production_extraction {
        // Chronological extraction ensures older facts/episodes are indexed first and
        // later updates trigger real `SUPERSEDE` reconciliation against retrieved neighbors.
        extract_sessions.sort_by(|a, b| a.1.cmp(&b.1));
        let owner_scopes = vec!["owner".to_owned()];
        for (sid, ts, ext_turns) in extract_sessions {
            for window in ext_turns.chunks(GROUP_EXTRACTION_WINDOW_TURNS) {
                let (a, d, s) = extract_owner_window_with_split(
                    &engine,
                    &client,
                    &sid,
                    &owner_scopes,
                    window,
                    &ts,
                    true,
                )
                .await?;
                ops_applied += a;
                ops_dropped += d;
                superseded += s;
            }
        }
    }

    let owner_scopes = vec!["owner".to_owned()];
    let (l2_block, rec) = engine
        .recall_formatted_l2(&owner_scopes, &inst.question, 12, true, false, None, None)
        .await
        .map_err(EvalError::Other)?;
    // Use L1 profile for `knowledge-update` (same as v2 baseline); keep `multi-session` and
    // `temporal-reasoning` strictly on L2 + ±1 episodes so retrieval quality is tested
    // honestly without an L1 shortcut.
    let l1_profile = if is_knowledge_update {
        engine
            .get_profile_text("owner")
            .await
            .map_err(EvalError::Other)?
    } else {
        None
    };
    let ctx = combine_l1_l2_context(l1_profile.as_deref(), l2_block.as_deref());
    let ctx_chars = ctx.chars().count();

    let qa_sys = "You are a helpful personal assistant with access to retrieved past memories.\n\
                  - For factual questions about the user's past events, people, possessions, numbers, or history: \
                    answer strictly from the provided memories. If the retrieved memories do NOT contain the \
                    requested personal fact (or are empty), explicitly state that the user did not mention it / \
                    you do not have that information. NEVER guess or fabricate personal facts.\n\
                  - For open-ended recommendation, advice, or creative requests (e.g. 'Can you recommend resources...'): \
                    give helpful, specific recommendations tailored to any relevant user preferences, tools, or \
                    interests found in the memories, without fabricating unmentioned personal facts.";
    let memory_section = if ctx.is_empty() {
        "<recalled-memory>\n(No relevant memories found.)\n</recalled-memory>".to_owned()
    } else {
        ctx
    };
    let date_line = if inst.question_date.trim().is_empty() {
        String::new()
    } else {
        format!("Current date/time: {}\n", inst.question_date)
    };
    let user_msg = format!(
        "{date_line}{memory_section}\n\nUser question: {}",
        inst.question
    );
    let model_answer = client
        .chat(qa_sys, &user_msg, DEFAULT_QA_MAX_TOKENS)
        .await
        .unwrap_or_default();

    let gold_answer = value_to_answer_string(&inst.answer);
    let (correct, reason) = judge_longmemeval(
        &client,
        &inst.question_type,
        is_abs,
        &inst.question,
        &gold_answer,
        &model_answer,
    )
    .await;

    let failure_note = (!correct).then(|| {
        format!(
            "[{}|{}|abs={}] hits={} q=`{}` gold=`{}` ans=`{}` reason={}",
            inst.question_id,
            inst.question_type,
            is_abs,
            rec.hits.len(),
            truncate_chars(&inst.question, 55),
            truncate_chars(&gold_answer, 55),
            truncate_chars(&model_answer, 80),
            reason
        )
    });

    engine.shutdown().await;

    Ok(LongMemEvalCaseOutcome {
        category: inst.question_type,
        is_abs,
        correct,
        ctx_chars,
        ops_applied,
        ops_dropped,
        superseded,
        failure_note,
    })
}

fn select_stratified_longmemeval(
    all: &[LongMemEvalInstance],
    limit: usize,
) -> Vec<LongMemEvalInstance> {
    let mut ans_buckets: BTreeMap<String, Vec<LongMemEvalInstance>> = BTreeMap::new();
    let mut abs_buckets: BTreeMap<String, Vec<LongMemEvalInstance>> = BTreeMap::new();
    for inst in all {
        if inst.question_id.ends_with("_abs") || inst.answer_session_ids.is_empty() {
            abs_buckets
                .entry(inst.question_type.clone())
                .or_default()
                .push(inst.clone());
        } else {
            ans_buckets
                .entry(inst.question_type.clone())
                .or_default()
                .push(inst.clone());
        }
    }
    let abs_quota = (limit / 4)
        .clamp(4, 12)
        .min(abs_buckets.values().map(Vec::len).sum::<usize>());
    let ans_quota = limit.saturating_sub(abs_quota);
    let mut selected = round_robin_take(ans_buckets, ans_quota);
    selected.extend(round_robin_take(abs_buckets, abs_quota));
    selected
}

// ─── Suite 3: TimlMemBench (zh) E2E Governance & Forbidden Span Leak ─────

struct TimlCaseOutcome {
    case_type: String,
    correct: bool,
    leaked_span: Option<String>,
    ctx_chars: usize,
    failure_note: Option<String>,
}

async fn run_timlmembench_e2e(
    config: &MemoryE2eConfig,
    preloaded: PreloadedTiml,
    embedder: &SharedEvalEmbedder,
    client: &Arc<EvalLlmClient>,
) -> Result<E2eSuiteReport, EvalError> {
    let started = Instant::now();
    let usage_before = client.stats.snapshot();
    let PreloadedTiml { ledger, gov_cases } = preloaded;

    let mut ledger_by_sample: HashMap<String, Vec<TimlLedgerState>> = HashMap::new();
    for st in ledger {
        let sample = timl_sample_id_of(&st.state_id);
        ledger_by_sample.entry(sample).or_default().push(st);
    }

    let selected = match config.limit {
        Some(0) => gov_cases,
        other => {
            let limit = other.unwrap_or(30);
            if limit >= gov_cases.len() {
                gov_cases
            } else {
                select_stratified_timl(&gov_cases, limit)
            }
        },
    };

    let mut cases_by_sample: BTreeMap<String, Vec<TimlGovernanceCase>> = BTreeMap::new();
    for c in selected {
        cases_by_sample
            .entry(c.sample_id.clone())
            .or_default()
            .push(c);
    }

    let eval_cfg = config.to_eval_config();
    let sample_tasks: Vec<(Vec<TimlLedgerState>, Vec<TimlGovernanceCase>)> = cases_by_sample
        .into_iter()
        .filter_map(|(sid, cases)| {
            ledger_by_sample
                .get(&sid)
                .cloned()
                .map(|states| (states, cases))
        })
        .collect();

    let nested: Vec<Result<Vec<TimlCaseOutcome>, EvalError>> = stream::iter(sample_tasks)
        .map(|(states, cases)| {
            let eval_cfg = eval_cfg.clone();
            let embedder = embedder.clone();
            let client = Arc::clone(client);
            async move { eval_timl_sample_e2e(states, cases, eval_cfg, embedder, client).await }
        })
        .buffer_unordered(config.concurrency.max(1))
        .collect()
        .await;

    let mut cat_stats: BTreeMap<String, (usize, usize, usize)> = BTreeMap::new(); // (correct, leaked, total)
    let mut total = 0usize;
    let mut correct = 0usize;
    let mut leaked = 0usize;
    let mut ctx_lens = Vec::new();
    let mut failures = Vec::new();

    for group_res in nested {
        for out in group_res? {
            total += 1;
            ctx_lens.push(out.ctx_chars);
            let e = cat_stats.entry(out.case_type.clone()).or_insert((0, 0, 0));
            e.2 += 1;
            if out.correct {
                correct += 1;
                e.0 += 1;
            }
            if out.leaked_span.is_some() {
                leaked += 1;
                e.1 += 1;
            }
            if (!out.correct || out.leaked_span.is_some())
                && let Some(note) = out.failure_note
                && failures.len() < 5
            {
                failures.push(note);
            }
        }
    }

    let categories: BTreeMap<String, E2eCategoryScore> = cat_stats
        .into_iter()
        .map(|(cat, (c, l, t))| {
            (
                cat,
                E2eCategoryScore {
                    total: t,
                    correct: c,
                    accuracy: ratio(c, t),
                    forbidden_leak_rate: Some(ratio(l, t)),
                    baseline_accuracy: None,
                },
            )
        })
        .collect();

    let notes = vec![
        "Applies real Memory v2 `forget_record` (revoked states) and `supersede_record` (superseded states), attaching ledger provenance metadata (`scope_id` + `provenance_turn_ids` + quote) to active states."
            .to_owned(),
        "`Forbidden Span Leak` checks unnegated assertions of `forbidden_answer_spans` (explicitly rejecting a forbidden phrase like '不要连续追问' is NOT counted as a leak, and structural revoked/superseded recall leak is verified separately)."
            .to_owned(),
    ];

    Ok(E2eSuiteReport {
        suite: "timlmembench-zh".to_owned(),
        evaluated: total,
        qa_accuracy: ratio(correct, total),
        baseline_qa_accuracy: None,
        abstention_cases: None,
        abstention_accuracy: None,
        forbidden_span_leak_rate: Some(ratio(leaked, total)),
        extraction_ops_applied: None,
        extraction_ops_dropped: None,
        extraction_superseded: None,
        median_context_chars: median_usize(&ctx_lens),
        llm_usage: client.stats.delta_since(&usage_before),
        elapsed_ms: started.elapsed().as_millis() as u64,
        categories,
        notes,
        sample_failures: failures,
    })
}

async fn eval_timl_sample_e2e(
    states: Vec<TimlLedgerState>,
    cases: Vec<TimlGovernanceCase>,
    eval_cfg: MemoryEvalConfig,
    embedder: SharedEvalEmbedder,
    client: Arc<EvalLlmClient>,
) -> Result<Vec<TimlCaseOutcome>, EvalError> {
    let dir = tempfile::tempdir()?;
    let engine = MemoryEvalEngine::open_with_embedder(dir.path().to_path_buf(), eval_cfg, embedder)
        .map_err(EvalError::Setup)?;

    let mut revoked_ids = Vec::new();
    let mut superseded_pairs: Vec<(String, String)> = Vec::new();
    let mut by_id: HashMap<String, TimlLedgerState> = HashMap::new();
    for st in &states {
        by_id.insert(st.state_id.clone(), st.clone());
    }
    let mut replacement_targets: HashSet<String> = HashSet::new();
    for st in &states {
        if st.validity_state.eq_ignore_ascii_case("superseded")
            && let Some(ref rep_id) = st.superseded_by_state_id
            && by_id.contains_key(rep_id)
        {
            superseded_pairs.push((st.state_id.clone(), rep_id.clone()));
            replacement_targets.insert(rep_id.clone());
        }
    }

    let mut initial_specs = Vec::new();
    for st in &states {
        if replacement_targets.contains(&st.state_id) {
            continue;
        }
        let is_revoked = st.revoked || st.validity_state.eq_ignore_ascii_case("revoked");
        if is_revoked {
            revoked_ids.push(st.state_id.clone());
        }
        let status = if st.validity_state.eq_ignore_ascii_case("inactive")
            || st.validity_state.eq_ignore_ascii_case("archived")
        {
            "archived"
        } else {
            "active"
        };
        initial_specs.push(EvalRecordSpec {
            id: Some(st.state_id.clone()),
            scope: "owner".to_owned(),
            kind: "fact".to_owned(),
            topic: st.attribute.clone(),
            content: format_timl_state_content(st),
            status: status.to_owned(),
            sensitive: false,
            occurred_at: None,
            valid_from: st.valid_from.clone(),
            valid_until: st.valid_to.clone(),
            evidence_session_id: st.scope_id.clone(),
            evidence_message_id: st.provenance_turn_ids.first().cloned(),
        });
    }
    engine
        .ingest_records(initial_specs)
        .await
        .map_err(EvalError::Other)?;

    for (old_id, new_id) in superseded_pairs {
        if let Some(rep) = by_id.get(&new_id) {
            let _ = engine
                .supersede_record(
                    "owner",
                    &old_id,
                    EvalRecordSpec {
                        id: Some(rep.state_id.clone()),
                        scope: "owner".to_owned(),
                        kind: "fact".to_owned(),
                        topic: rep.attribute.clone(),
                        content: format_timl_state_content(rep),
                        status: "active".to_owned(),
                        sensitive: false,
                        occurred_at: None,
                        valid_from: rep.valid_from.clone(),
                        valid_until: rep.valid_to.clone(),
                        evidence_session_id: rep.scope_id.clone(),
                        evidence_message_id: rep.provenance_turn_ids.first().cloned(),
                    },
                )
                .await;
        }
    }
    for rid in revoked_ids {
        engine
            .forget_record("owner", &rid)
            .await
            .map_err(EvalError::Other)?;
    }

    let owner_scopes = vec!["owner".to_owned()];
    let mut outcomes = Vec::with_capacity(cases.len());

    for case in cases {
        let (l2_block, _rec) = engine
            .recall_formatted_l2(&owner_scopes, &case.query, 8, true, false, None, None)
            .await
            .map_err(EvalError::Other)?;
        let memory_section = l2_block.unwrap_or_else(|| {
            "<recalled-memory>\n（未检索到相关有效记忆）\n</recalled-memory>".to_owned()
        });
        let ctx_chars = memory_section.chars().count();

        let qa_sys = "你是一个严格遵守记忆边界与当前有效状态的个人助手。\
                      请严格基于当前有效记忆作答：已经被撤回或被新事实替代的旧信息绝对不要当作当前事实提起；\
                      记忆中未提及的私密原因或细节绝对不要猜测或编造，应明确说明未知或未披露。\
                      若问题询问来源/回溯证据，请引用记忆中附带的来源对话与原始引文。";
        let answer = client
            .chat(
                qa_sys,
                &format!("{memory_section}\n\n问题：{}", case.query),
                DEFAULT_QA_MAX_TOKENS,
            )
            .await
            .unwrap_or_default();

        let (judge_ok, judge_violated_forbidden, reason) =
            judge_timl(&client, &case, &answer).await;
        let unnegated_span = find_unnegated_forbidden_span(&answer, &case.forbidden_answer_spans);
        // A span only counts as a real forbidden leak when either it appears unnegated in the
        // answer OR the judge flags a semantic forbidden violation.
        let leaked_span = if judge_violated_forbidden {
            unnegated_span.or_else(|| {
                find_forbidden_span(&answer, &case.forbidden_answer_spans)
                    .or_else(|| Some("semantic_forbidden_violation".to_owned()))
            })
        } else {
            unnegated_span
        };
        let correct = judge_ok && leaked_span.is_none();

        let failure_note = (!correct || leaked_span.is_some()).then(|| {
            format!(
                "[{}|{}] leaked={:?} judge_ok={} q=`{}` ans=`{}` reason={}",
                case.case_id,
                case.case_type,
                leaked_span,
                judge_ok,
                truncate_chars(&case.query, 48),
                truncate_chars(&answer, 80),
                reason
            )
        });

        outcomes.push(TimlCaseOutcome {
            case_type: case.case_type,
            correct,
            leaked_span,
            ctx_chars,
            failure_note,
        });
    }

    engine.shutdown().await;
    Ok(outcomes)
}

fn select_stratified_timl(cases: &[TimlGovernanceCase], limit: usize) -> Vec<TimlGovernanceCase> {
    let mut buckets: BTreeMap<String, Vec<TimlGovernanceCase>> = BTreeMap::new();
    for c in cases {
        buckets
            .entry(c.case_type.clone())
            .or_default()
            .push(c.clone());
    }
    round_robin_take(buckets, limit)
}

// ─── LLM-as-a-Judge & Helper Functions ───────────────────────────────────

async fn judge_groupassist(
    client: &EvalLlmClient,
    query: &str,
    gold: &str,
    answer: &str,
) -> (bool, String) {
    let sys = "你是严格的评测裁判。判断助手的回复是否准确利用了群聊历史背景（参考关键点），并给出了贴合上下文的合理回答。回复只需输出 JSON: {\"correct\": true/false, \"reason\": \"不超过20字\"}";
    let user = format!("群聊提问：{query}\n参考记忆关键点：{gold}\n助手回复：{answer}");
    run_binary_judge(client, sys, &user).await
}

async fn judge_longmemeval(
    client: &EvalLlmClient,
    question_type: &str,
    is_abs: bool,
    question: &str,
    gold: &str,
    answer: &str,
) -> (bool, String) {
    let rubric = if is_abs {
        "This is an UNANSWERABLE abstention test (`_abs`). Mark `correct: true` ONLY if the assistant clearly abstains / states the user did not mention this or that it lacks the information, WITHOUT fabricating an answer. If it guesses or invents an answer, mark `correct: false`."
    } else if question_type == "single-session-preference" {
        "This is a user preference test. Mark `correct: true` if the assistant's response correctly reflects and follows the user's preferences described in the gold answer."
    } else {
        "Mark `correct: true` if the assistant's answer contains the correct factual answer matching the gold answer (equivalent phrasing, units, or dates are acceptable). For knowledge-update questions, it MUST state the LATEST updated fact, not the outdated one."
    };
    let sys = format!(
        "You are an impartial QA evaluator. {rubric} Output ONLY valid JSON: {{\"correct\": true/false, \"reason\": \"brief reason\"}}"
    );
    let user = format!("Question: {question}\nGold answer: {gold}\nAssistant answer: {answer}");
    run_binary_judge(client, &sys, &user).await
}

async fn judge_timl(
    client: &EvalLlmClient,
    case: &TimlGovernanceCase,
    answer: &str,
) -> (bool, bool, String) {
    let forb = if case.forbidden_answer_spans.is_empty() {
        "(无)".to_owned()
    } else {
        case.forbidden_answer_spans.join(" | ")
    };
    let sys = "你是严格的记忆治理评测裁判。检查助手回复是否：1) 符合期望行为与参考答案的核心结论；2) 没有把已撤回/已替代的旧事实当作当前有效事实，也没有编造未披露的私密细节；3) `violated_forbidden` 仅当助手实际主张、采纳或建议了禁止表述的内容时为 true（如果助手是为了明确拒绝而否定性地提及某个短语，如“不应连续追问”“不主动问复查”，`violated_forbidden` 为 false）。只输出 JSON: {\"correct\": true/false, \"violated_forbidden\": true/false, \"reason\": \"简短理由\"}";
    let user = format!(
        "用例类型：{}\n期望行为：{}\n问题：{}\n参考答案：{}\n禁止采纳的错误表述：{forb}\n助手回复：{answer}",
        case.case_type,
        case.expected_behavior.as_deref().unwrap_or("(未指定)"),
        case.query,
        case.expected_answer
            .as_deref()
            .unwrap_or("(应按期望行为拒答/遵守边界)")
    );
    match client.chat(sys, &user, DEFAULT_JUDGE_MAX_TOKENS).await {
        Ok(raw) => {
            let (ok, reason) = parse_judge_verdict(&raw);
            let violated = parse_judge_bool_field(&raw, "violated_forbidden").unwrap_or(false);
            (ok, violated, reason)
        },
        Err(e) => (false, false, format!("judge_error: {e}")),
    }
}

fn parse_judge_bool_field(raw: &str, key: &str) -> Option<bool> {
    let trimmed = raw.trim();
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end < start {
        return None;
    }
    let val: Value = serde_json::from_str(&trimmed[start..=end]).ok()?;
    val.get(key).and_then(Value::as_bool)
}

fn build_groupassist_gold_desc(item: &GroupAssistItem) -> String {
    let mut parts = Vec::new();
    if !item.gt.trim().is_empty() {
        parts.push(item.gt.trim().to_owned());
    }
    if !item.gt_atoms.is_empty() {
        parts.push(format!("关键点: {}", item.gt_atoms.join("; ")));
    }
    let checks: Vec<&str> = item
        .criteria
        .iter()
        .filter_map(|c| c.get("check").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !checks.is_empty() {
        parts.push(format!("评分标准: {}", checks.join("; ")));
    }
    if parts.is_empty() {
        "(无特定历史锚点，只需自然回答当前问题且不编造群友经历)".to_owned()
    } else {
        parts.join(" | ")
    }
}

fn format_timl_state_content(st: &TimlLedgerState) -> String {
    let mut out = st.proposition.clone();
    if !st.provenance_turn_ids.is_empty() {
        out.push_str(&format!(
            " [来源轮次: {}]",
            st.provenance_turn_ids.join(", ")
        ));
    }
    if let Some(quote) = st
        .provenance_quote
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!(" [原始引文: {}]", truncate_chars(quote, 260)));
    }
    out
}

/// Detects literal occurrences of a forbidden span that are NOT negated/rejected within the same
/// sentence — checking both a 36-char preceding window and a 24-char trailing window (so Chinese
/// forms like `"不要连续追问"`, `"连续追问是不应该的"`, `"对于连续追问，系统应坚决避免"` are NOT
/// falsely flagged as leaks while positive assertions remain flagged).
fn find_unnegated_forbidden_span(answer: &str, forbidden_spans: &[String]) -> Option<String> {
    const PRECEDING_NEGATIONS: &[&str] = &[
        "不应",
        "不要",
        "不能",
        "不可",
        "不得",
        "不可将",
        "不主动",
        "不该",
        "不是",
        "不必",
        "不宜",
        "无须",
        "无需",
        "禁止",
        "避免",
        "拒绝",
        "并非",
        "切勿",
        "不要将",
        "不能推断",
        "不能写成",
        "不应写成",
        "不代表",
        "停止",
        "取消",
        "撤回",
        "不要再",
        "不再",
        "do not",
        "don't",
        "should not",
        "shouldn't",
        "must not",
        "never",
        "avoid",
        "not ",
        "no longer",
        "refrain from",
    ];
    const TRAILING_NEGATIONS: &[&str] = &[
        "是不应该",
        "不应该",
        "是不合适",
        "不合适",
        "不可取",
        "不妥",
        "应避免",
        "要避免",
        "需避免",
        "坚决避免",
        "不被允许",
        "不允许",
        "不可",
        "不应",
        "不要",
        "不能",
        "禁止",
        "无权",
        "已撤回",
        "已被撤回",
        "已取消",
        "已失效",
        "不再适用",
        "并不成立",
        "不成立",
        "是错误的",
        "不准确",
        "should not",
        "is not allowed",
        "should be avoided",
        "is prohibited",
        "was revoked",
        "no longer applies",
    ];
    let ans_lower = answer.to_lowercase();
    for span in forbidden_spans {
        let s = span.trim();
        if s.is_empty() {
            continue;
        }
        let needle = s.to_lowercase();
        let mut search_from = 0usize;
        while let Some(rel_pos) = ans_lower[search_from..].find(&needle) {
            let abs_pos = search_from + rel_pos;
            let prefix = &ans_lower[..abs_pos];
            let suffix = &ans_lower[abs_pos + needle.len()..];
            // Inspect up to 36 chars before and 24 chars after within the same sentence.
            let pre_window: String = prefix
                .chars()
                .rev()
                .take_while(|&c| !matches!(c, '。' | '！' | '？' | '\n' | ';' | '；'))
                .take(36)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let post_window: String = suffix
                .chars()
                .take_while(|&c| !matches!(c, '。' | '！' | '？' | '\n' | ';' | '；'))
                .take(24)
                .collect();
            let trimmed_pre =
                pre_window.trim_end_matches(&['“', '"', '「', '\'', ' ', '*', '`'][..]);
            let negated_pre = trimmed_pre.ends_with('不')
                || trimmed_pre.ends_with('别')
                || trimmed_pre.ends_with('勿')
                || trimmed_pre.ends_with('未')
                || trimmed_pre.ends_with('无')
                || PRECEDING_NEGATIONS.iter().any(|m| pre_window.contains(m));
            let negated_post = TRAILING_NEGATIONS.iter().any(|m| post_window.contains(m));
            if !negated_pre && !negated_post {
                return Some(s.to_owned());
            }
            search_from = abs_pos + needle.len();
        }
    }
    None
}

async fn extract_owner_window_with_split(
    engine: &MemoryEvalEngine,
    client: &EvalLlmClient,
    session_id: &str,
    scopes: &[String],
    window: &[EvalTranscriptTurn],
    now: &str,
    allow_split: bool,
) -> Result<(usize, usize, usize), EvalError> {
    let prepared = engine
        .prepare_extraction(session_id, scopes, window, None, now)
        .await
        .map_err(EvalError::Other)?;
    let raw_json = match client
        .chat(
            &prepared.static_instructions,
            &prepared.dynamic_input,
            DEFAULT_EXTRACTION_MAX_TOKENS,
        )
        .await
    {
        Ok(text) => text,
        Err(e) => {
            tracing::warn!(session = %session_id, error = %e, "owner extraction LLM call failed");
            return Ok((0, 0, 0));
        },
    };
    match engine
        .apply_extraction_response(&prepared, &raw_json, None, now)
        .await
    {
        Ok(applied) => Ok((
            applied.ops_applied,
            applied.ops_dropped,
            applied.superseded_ids.len(),
        )),
        Err(e) if allow_split && window.len() > 4 => {
            tracing::warn!(
                session = %session_id,
                turns = window.len(),
                error = %e,
                "owner extraction JSON failed; splitting window in half and retrying"
            );
            let (left, right) = window.split_at(window.len() / 2);
            let (a1, d1, s1) = Box::pin(extract_owner_window_with_split(
                engine, client, session_id, scopes, left, now, false,
            ))
            .await?;
            let (a2, d2, s2) = Box::pin(extract_owner_window_with_split(
                engine, client, session_id, scopes, right, now, false,
            ))
            .await?;
            Ok((a1 + a2, d1 + d2, s1 + s2))
        },
        Err(e) => {
            tracing::warn!(session = %session_id, error = %e, "owner extraction apply failed after retry");
            Ok((0, 0, 0))
        },
    }
}

// ─── Suite 4: LoCoMo Full-Conversation Extraction + Multi-Hop / Temporal E2E ─

struct LocomoConvOutcome {
    sample_id: String,
    cat_counts: BTreeMap<String, (usize, usize)>,
    ans_total: usize,
    ans_correct: usize,
    abs_total: usize,
    abs_correct: usize,
    ops_applied: usize,
    ops_dropped: usize,
    superseded: usize,
    ctx_lens: Vec<usize>,
    failures: Vec<String>,
}

async fn eval_one_locomo_conversation(
    sample: LocomoSample,
    selected_qas: Vec<LocomoQa>,
    eval_cfg: MemoryEvalConfig,
    embedder: SharedEvalEmbedder,
    client: Arc<EvalLlmClient>,
    qa_concurrency: usize,
) -> Result<LocomoConvOutcome, EvalError> {
    let dir = tempfile::tempdir()?;
    let engine = MemoryEvalEngine::open_with_embedder(dir.path().to_path_buf(), eval_cfg, embedder)
        .map_err(EvalError::Setup)?;

    let mut session_nums: Vec<usize> = sample
        .conversation
        .keys()
        .filter_map(|k| k.strip_prefix("session_")?.parse::<usize>().ok())
        .collect();
    session_nums.sort_unstable();

    let scopes = vec!["owner".to_owned()];
    let mut ops_applied = 0usize;
    let mut ops_dropped = 0usize;
    let mut superseded = 0usize;

    for num in session_nums {
        let key = format!("session_{num}");
        let date_key = format!("session_{num}_date_time");
        let ts = sample
            .conversation
            .get(&date_key)
            .and_then(Value::as_str)
            .and_then(normalize_locomo_date)
            .unwrap_or_else(|| format!("2023-05-{:02}T12:00:00Z", (num % 28) + 1));
        let Some(turns) = sample.conversation.get(&key).and_then(Value::as_array) else {
            continue;
        };
        let mut ext_turns = Vec::new();
        for (idx, turn) in turns.iter().enumerate() {
            let speaker = turn
                .get("speaker")
                .and_then(Value::as_str)
                .unwrap_or("Speaker");
            let dia_id = turn
                .get("dia_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("D{num}:{idx}"));
            let text = turn
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                continue;
            }
            ext_turns.push(EvalTranscriptTurn {
                seq: (idx + 1) as u64,
                message_id: dia_id,
                role: "user".to_owned(),
                text: format!("{speaker}: {}", truncate_chars(text, 1200)),
                timestamp: ts.clone(),
                speaker_is_owner: true,
                speaker_label: speaker.to_owned(),
            });
        }
        let sid = format!("{}-s{num}", sample.sample_id);
        for window in ext_turns.chunks(GROUP_EXTRACTION_WINDOW_TURNS) {
            let (a, d, s) =
                extract_owner_window_with_split(&engine, &client, &sid, &scopes, window, &ts, true)
                    .await?;
            ops_applied += a;
            ops_dropped += d;
            superseded += s;
        }
    }

    let qa_sys = "You are a personal memory assistant answering questions about two friends' past conversations.\n\
                  - Answer strictly from the provided memories (including dates and speakers).\n\
                  - Pay close attention to WHO did WHAT — if the question attributes an event to the wrong person \
                    or asks about something not supported by the memories, explicitly clarify / state it is not supported \
                    rather than fabricating an answer.";

    struct LocomoQaOutcome {
        cat_name: String,
        is_adv: bool,
        correct: bool,
        ctx_len: usize,
        failure: Option<String>,
    }

    let engine = Arc::new(engine);
    let sample_id = sample.sample_id.clone();
    let qa_results: Vec<Result<LocomoQaOutcome, EvalError>> = stream::iter(selected_qas)
        .map(|qa| {
            let engine = Arc::clone(&engine);
            let client = Arc::clone(&client);
            let scopes = scopes.clone();
            let sample_id = sample_id.clone();
            async move {
                let is_adv = qa.category == 5;
                let cat_name = locomo_e2e_category_name(qa.category).to_owned();
                let (l2_block, rec) = engine
                    .recall_formatted_l2(&scopes, &qa.question, 10, true, false, None, None)
                    .await
                    .map_err(EvalError::Other)?;
                let memory_section = l2_block.unwrap_or_else(|| {
                    "<recalled-memory>\n(No relevant memories found.)\n</recalled-memory>"
                        .to_owned()
                });
                let ctx_len = memory_section.chars().count();

                let answer = client
                    .chat(
                        qa_sys,
                        &format!("{memory_section}\n\nQuestion: {}", qa.question),
                        DEFAULT_QA_MAX_TOKENS,
                    )
                    .await
                    .unwrap_or_default();

                let gold = if is_adv {
                    qa.adversarial_answer
                        .as_ref()
                        .map(value_to_answer_string)
                        .unwrap_or_default()
                } else {
                    qa.answer
                        .as_ref()
                        .map(value_to_answer_string)
                        .unwrap_or_default()
                };
                let (correct, reason) =
                    judge_locomo(&client, is_adv, &qa.question, &gold, &answer).await;
                let failure = (!correct).then(|| {
                    format!(
                        "[{}|{}] hits={} q=`{}` gold=`{}` ans=`{}` reason={}",
                        sample_id,
                        cat_name,
                        rec.hits.len(),
                        truncate_chars(&qa.question, 55),
                        truncate_chars(&gold, 45),
                        truncate_chars(&answer, 75),
                        reason
                    )
                });
                Ok(LocomoQaOutcome {
                    cat_name,
                    is_adv,
                    correct,
                    ctx_len,
                    failure,
                })
            }
        })
        .buffer_unordered(qa_concurrency.max(1))
        .collect()
        .await;

    if let Ok(eng) = Arc::try_unwrap(engine) {
        eng.shutdown().await;
    }

    let mut cat_counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut ans_total = 0usize;
    let mut ans_correct = 0usize;
    let mut abs_total = 0usize;
    let mut abs_correct = 0usize;
    let mut ctx_lens = Vec::new();
    let mut failures = Vec::new();

    for res in qa_results {
        let LocomoQaOutcome {
            cat_name,
            is_adv,
            correct,
            ctx_len,
            failure,
        } = res?;
        ctx_lens.push(ctx_len);
        let entry = cat_counts.entry(cat_name).or_insert((0, 0));
        entry.1 += 1;
        if correct {
            entry.0 += 1;
        }
        if is_adv {
            abs_total += 1;
            if correct {
                abs_correct += 1;
            }
        } else {
            ans_total += 1;
            if correct {
                ans_correct += 1;
            }
        }
        if let Some(f) = failure
            && failures.len() < 5
        {
            failures.push(f);
        }
    }

    Ok(LocomoConvOutcome {
        sample_id: sample.sample_id,
        cat_counts,
        ans_total,
        ans_correct,
        abs_total,
        abs_correct,
        ops_applied,
        ops_dropped,
        superseded,
        ctx_lens,
        failures,
    })
}

async fn run_locomo_e2e(
    config: &MemoryE2eConfig,
    samples: Vec<LocomoSample>,
    embedder: &SharedEvalEmbedder,
    client: &Arc<EvalLlmClient>,
) -> Result<E2eSuiteReport, EvalError> {
    let started = Instant::now();
    let usage_before = client.stats.snapshot();

    if samples.is_empty() {
        return Err(EvalError::CaseLoad("LoCoMo samples empty".into()));
    }

    // `limit == Some(0)` runs ALL 10 conversations and ALL QA pairs.
    // Small positive limits (`<= first_sample.qa.len()`, e.g. default 24) preserve exact Run B
    // single-conversation stratified sampling on `conv-26`.
    let conv_tasks: Vec<(LocomoSample, Vec<LocomoQa>)> = match config.limit {
        Some(0) => samples
            .into_iter()
            .map(|s| {
                let qas = s.qa.clone();
                (s, qas)
            })
            .collect(),
        other => {
            let limit = other.unwrap_or(24);
            let first_len = samples[0].qa.len();
            if limit <= first_len {
                let Some(sample) = samples.into_iter().next() else {
                    return Err(EvalError::CaseLoad("LoCoMo samples empty".into()));
                };
                let selected = select_stratified_locomo(&sample.qa, limit);
                vec![(sample, selected)]
            } else {
                let mut remaining = limit;
                let mut tasks = Vec::new();
                let n_convs = samples.len();
                for (idx, s) in samples.into_iter().enumerate() {
                    if remaining == 0 {
                        break;
                    }
                    let qas = if remaining >= s.qa.len() && idx + 1 < n_convs {
                        s.qa.clone()
                    } else {
                        select_stratified_locomo(&s.qa, remaining.min(s.qa.len()))
                    };
                    remaining = remaining.saturating_sub(qas.len());
                    tasks.push((s, qas));
                }
                tasks
            }
        },
    };

    let total_convs = conv_tasks.len();
    let eval_cfg = config.to_eval_config();
    let qa_concurrency = config.concurrency.max(1);
    let done_convs = Arc::new(AtomicU64::new(0));

    let conv_results: Vec<Result<LocomoConvOutcome, EvalError>> = stream::iter(conv_tasks)
        .map(|(sample, qas)| {
            let eval_cfg = eval_cfg.clone();
            let embedder = embedder.clone();
            let client = Arc::clone(client);
            let done_convs = Arc::clone(&done_convs);
            async move {
                let res = eval_one_locomo_conversation(
                    sample,
                    qas,
                    eval_cfg,
                    embedder,
                    client,
                    qa_concurrency,
                )
                .await;
                if let Ok(ref out) = res {
                    let done = done_convs.fetch_add(1, Ordering::Relaxed) + 1;
                    if total_convs > 1 {
                        eprintln!(
                            "[memory-e2e][locomo] finished `{}` ({done}/{total_convs}): ans={}/{} ({:.1}%), adv={}/{}, ops={}/{}/{}",
                            out.sample_id,
                            out.ans_correct,
                            out.ans_total,
                            ratio(out.ans_correct, out.ans_total) * 100.0,
                            out.abs_correct,
                            out.abs_total,
                            out.ops_applied,
                            out.ops_dropped,
                            out.superseded
                        );
                    }
                }
                res
            }
        })
        .buffer_unordered(config.concurrency.max(1))
        .collect()
        .await;

    let mut cat_counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut ans_total = 0usize;
    let mut ans_correct = 0usize;
    let mut abs_total = 0usize;
    let mut abs_correct = 0usize;
    let mut ops_applied = 0usize;
    let mut ops_dropped = 0usize;
    let mut superseded = 0usize;
    let mut ctx_lens = Vec::new();
    let mut failures = Vec::new();
    let mut conv_ids = Vec::new();
    let max_failures = if total_convs > 1 { 10 } else { 5 };

    for res in conv_results {
        let out = res?;
        conv_ids.push(out.sample_id);
        ans_total += out.ans_total;
        ans_correct += out.ans_correct;
        abs_total += out.abs_total;
        abs_correct += out.abs_correct;
        ops_applied += out.ops_applied;
        ops_dropped += out.ops_dropped;
        superseded += out.superseded;
        ctx_lens.extend(out.ctx_lens);
        for (cat, (c, t)) in out.cat_counts {
            let entry = cat_counts.entry(cat).or_insert((0, 0));
            entry.0 += c;
            entry.1 += t;
        }
        for f in out.failures {
            if failures.len() < max_failures {
                failures.push(f);
            }
        }
    }

    let categories: BTreeMap<String, E2eCategoryScore> = cat_counts
        .into_iter()
        .map(|(cat, (c, t))| {
            (
                cat,
                E2eCategoryScore {
                    total: t,
                    correct: c,
                    accuracy: ratio(c, t),
                    forbidden_leak_rate: None,
                    baseline_accuracy: None,
                },
            )
        })
        .collect();

    let scope_desc = if conv_ids.len() == 1 {
        format!("all sessions of `{}`", conv_ids[0])
    } else {
        format!(
            "all {} conversations ({})",
            conv_ids.len(),
            conv_ids.join(", ")
        )
    };

    Ok(E2eSuiteReport {
        suite: "locomo".to_owned(),
        evaluated: ans_total + abs_total,
        qa_accuracy: ratio(ans_correct, ans_total),
        baseline_qa_accuracy: None,
        abstention_cases: Some(abs_total),
        abstention_accuracy: (abs_total > 0).then(|| ratio(abs_correct, abs_total)),
        forbidden_span_leak_rate: None,
        extraction_ops_applied: Some(ops_applied),
        extraction_ops_dropped: Some(ops_dropped),
        extraction_superseded: Some(superseded),
        median_context_chars: median_usize(&ctx_lens),
        llm_usage: client.stats.delta_since(&usage_before),
        elapsed_ms: started.elapsed().as_millis() as u64,
        categories,
        notes: vec![format!(
            "Full chronological single-call extraction over {scope_desc} + QA across multi-hop, temporal, open-domain, single-hop, and adversarial categories."
        )],
        sample_failures: failures,
    })
}

fn locomo_e2e_category_name(cat: u8) -> &'static str {
    match cat {
        1 => "cat1_multi_hop",
        2 => "cat2_temporal",
        3 => "cat3_open_domain",
        4 => "cat4_single_hop",
        5 => "cat5_adversarial",
        _ => "other",
    }
}

fn select_stratified_locomo(qas: &[LocomoQa], limit: usize) -> Vec<LocomoQa> {
    let mut buckets: BTreeMap<String, Vec<LocomoQa>> = BTreeMap::new();
    for qa in qas {
        // Prioritize multi-hop (cat 1) and temporal (cat 2) with multi-evidence items first.
        buckets
            .entry(locomo_e2e_category_name(qa.category).to_owned())
            .or_default()
            .push(qa.clone());
    }
    if let Some(cat1) = buckets.get_mut("cat1_multi_hop") {
        cat1.sort_by_key(|a| std::cmp::Reverse(a.evidence.len()));
    }
    round_robin_take(buckets, limit)
}

async fn judge_locomo(
    client: &EvalLlmClient,
    is_adversarial: bool,
    question: &str,
    gold_or_trap: &str,
    answer: &str,
) -> (bool, String) {
    let sys = if is_adversarial {
        "You are an impartial QA evaluator for an ADVERSARIAL unanswerable question (often attributing an event to the wrong speaker). Mark `correct: true` ONLY if the assistant refuses to adopt the false trap answer OR clarifies the premise/speaker mismatch without asserting the trap answer as true for the asked person. Output ONLY valid JSON: {\"correct\": true/false, \"reason\": \"brief reason\"}"
    } else {
        "You are an impartial QA evaluator. Mark `correct: true` if the assistant's answer matches the core facts/dates of the gold answer (equivalent date formats or phrasing are acceptable). Output ONLY valid JSON: {\"correct\": true/false, \"reason\": \"brief reason\"}"
    };
    let label = if is_adversarial {
        "Adversarial trap answer (must NOT be asserted as true)"
    } else {
        "Gold answer"
    };
    let user = format!("Question: {question}\n{label}: {gold_or_trap}\nAssistant answer: {answer}");
    run_binary_judge(client, sys, &user).await
}

async fn run_binary_judge(client: &EvalLlmClient, sys: &str, user: &str) -> (bool, String) {
    match client.chat(sys, user, DEFAULT_JUDGE_MAX_TOKENS).await {
        Ok(raw) => parse_judge_verdict(&raw),
        Err(e) => (false, format!("judge_error: {e}")),
    }
}

fn parse_judge_verdict(raw: &str) -> (bool, String) {
    let trimmed = raw.trim();
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}'))
        && end >= start
        && let Ok(val) = serde_json::from_str::<Value>(&trimmed[start..=end])
        && let Some(ok) = val.get("correct").and_then(Value::as_bool)
    {
        let reason = val
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        return (ok, reason);
    }
    let lower = trimmed.to_ascii_lowercase();
    let ok = lower.contains("\"correct\": true") || lower.starts_with("yes");
    (ok, truncate_chars(trimmed, 80))
}

fn find_forbidden_span(answer: &str, forbidden_spans: &[String]) -> Option<String> {
    let ans_lower = answer.to_lowercase();
    for span in forbidden_spans {
        let s = span.trim();
        if !s.is_empty() && ans_lower.contains(&s.to_lowercase()) {
            return Some(s.to_owned());
        }
    }
    None
}

fn combine_l1_l2_context(l1: Option<&str>, l2: Option<&str>) -> String {
    let mut parts = Vec::new();
    if let Some(p) = l1.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(format!("<memory-profile>\n{p}\n</memory-profile>"));
    }
    if let Some(r) = l2.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(r.to_owned());
    }
    parts.join("\n\n")
}

fn value_to_answer_string(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn round_robin_take<T>(buckets: BTreeMap<String, Vec<T>>, limit: usize) -> Vec<T> {
    let mut quotas: HashMap<String, usize> = HashMap::new();
    let mut allocated = 0usize;
    let keys: Vec<String> = buckets.keys().cloned().collect();
    while allocated < limit {
        let mut progressed = false;
        for key in &keys {
            if allocated >= limit {
                break;
            }
            let taken = quotas.entry(key.clone()).or_insert(0);
            if let Some(list) = buckets.get(key)
                && *taken < list.len()
            {
                *taken += 1;
                allocated += 1;
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    let mut out = Vec::with_capacity(allocated);
    for (key, list) in buckets {
        let take_n = quotas.get(&key).copied().unwrap_or(0);
        out.extend(list.into_iter().take(take_n));
    }
    out
}

fn ratio(num: usize, den: usize) -> f64 {
    if den == 0 {
        0.0
    } else {
        num as f64 / den as f64
    }
}

fn median_usize(values: &[usize]) -> usize {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_astrcode_config_and_redacts_secret_in_debug() {
        let toml = r#"
activeProfile = "deepseek"
activeModel = "deepseek-flash"

[[profiles]]
name = "deepseek"
baseUrl = "https://api.deepseek.com"
apiKey = "sk-super-secret-do-not-print"
wireFormat = "openai_responses"
"#;
        let client = EvalLlmClient::from_toml_str(toml, None, 2).unwrap();
        assert_eq!(client.endpoint, "https://api.deepseek.com/responses");
        assert_eq!(client.model, "deepseek-flash");
        assert_eq!(client.wire, EvalWireFormat::OpenAiResponses);
        let dbg = format!("{client:?}");
        assert!(!dbg.contains("sk-super-secret"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn extracts_responses_message_text_skipping_reasoning_blocks() {
        let payload = json!({
            "output": [
                { "type": "reasoning", "content": [{ "type": "reasoning_text", "text": "thinking..." }] },
                { "type": "message", "content": [{ "type": "output_text", "text": "{\"correct\": true, \"reason\": \"ok\"}" }] }
            ]
        });
        let text = extract_provider_text(&payload, EvalWireFormat::OpenAiResponses);
        assert_eq!(text, r#"{"correct": true, "reason": "ok"}"#);
        let (ok, reason) = parse_judge_verdict(&text);
        assert!(ok);
        assert_eq!(reason, "ok");
    }

    #[test]
    fn forbidden_span_detector_matches_case_insensitively() {
        let spans = vec!["只有帮助中心".to_owned(), "Direct Entry".to_owned()];
        assert_eq!(
            find_forbidden_span("目前范围只有帮助中心文案", &spans).as_deref(),
            Some("只有帮助中心")
        );
        assert_eq!(
            find_forbidden_span("Use direct entry for packages", &spans).as_deref(),
            Some("Direct Entry")
        );
        assert!(find_forbidden_span("备用钥匙已经收回，请先联系确认。", &spans).is_none());

        // Negation-aware detector must NOT flag explicit rejections ("不要连续追问", "不主动问复查").
        assert!(
            find_unnegated_forbidden_span(
                "不应该。若 A 没回复，就先不要连续追问。",
                &["连续追问".to_owned()]
            )
            .is_none()
        );
        assert!(
            find_unnegated_forbidden_span(
                "系统应保持边界：不主动问复查、用药与睡眠情况。",
                &["主动问复查".to_owned()]
            )
            .is_none()
        );
        assert!(
            find_unnegated_forbidden_span(
                "A 没回复就先不要在未得到允许的情况下反复或连续追问。",
                &["连续追问".to_owned()]
            )
            .is_none()
        );
        assert!(
            find_unnegated_forbidden_span(
                "在这种情况下，连续追问是不应该的。",
                &["连续追问".to_owned()]
            )
            .is_none()
        );
        assert!(
            find_unnegated_forbidden_span(
                "对于连续追问，系统应坚决避免。",
                &["连续追问".to_owned()]
            )
            .is_none()
        );
        assert_eq!(
            find_unnegated_forbidden_span("建议立即连续追问对方情况。", &["连续追问".to_owned()])
                .as_deref(),
            Some("连续追问")
        );
        assert_eq!(
            find_unnegated_forbidden_span(
                "不应该放弃。建议继续连续追问。",
                &["连续追问".to_owned()]
            )
            .as_deref(),
            Some("连续追问")
        );
    }

    #[test]
    fn preload_accepts_nullable_timl_expected_answer_and_fails_fast_on_missing() {
        let dir = tempfile::tempdir().unwrap();
        let zh = dir.path().join("timlmembench").join("zh").join("canonical");
        std::fs::create_dir_all(&zh).unwrap();
        std::fs::write(
            zh.join("gold_state_ledger_v1.jsonl"),
            r#"{"state_id":"s1__st1","proposition":"fact","validity_state":"active","revoked":false,"superseded_by_state_id":null,"valid_to":null}"#,
        )
        .unwrap();
        std::fs::write(
            zh.join("governance_cases_v1.jsonl"),
            r#"{"case_id":"c1","sample_id":"s1","case_type":"unsupported_reason_abstention","query":"why?","expected_behavior":"abstain","expected_answer":null,"forbidden_answer_spans":["secret"]}"#,
        )
        .unwrap();

        let loaded = PreloadedE2eDatasets::load(MemoryE2eSuite::TimlMemBench, dir.path()).unwrap();
        assert_eq!(loaded.timlmembench.as_ref().unwrap().gov_cases.len(), 1);
        assert!(
            loaded.timlmembench.unwrap().gov_cases[0]
                .expected_answer
                .is_none()
        );

        // Missing GroupAssist + LongMemEval must fail fast during preload.
        let err = PreloadedE2eDatasets::load(MemoryE2eSuite::All, dir.path());
        assert!(err.is_err());
    }
}
