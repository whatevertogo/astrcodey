//! P0 Memory v2 benchmark suites:
//! 1. `huggingface/recall-eval` (Parquet coding-agent traces, incl. Chinese `swe-chat`)
//! 2. `LongMemEval` (6 categories + `_abs` abstention)
//! 3. `TimlMemBench` (bilingual governance + activation: revoke, supersede, scope isolation)

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    MemoryBenchConfig, MemoryEvalError as EvalError, MetricAccumulator, SuiteMetrics,
    chunk_message_text,
    harness::{EvalRecordSpec, MemoryEvalEngine, SharedEvalEmbedder},
    resolve_suite_path, smoke, truncate_chars,
};

const PARQUET_HELPER_SCRIPT: &str = include_str!("memory_parquet.py");

// ============================================================================
// 1. huggingface/recall-eval
// ============================================================================

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RecallEvalTraceRow {
    pub session_id: String,
    #[serde(default)]
    pub sent_at: String,
    #[serde(default)]
    pub messages: Vec<RecallEvalMessage>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RecallEvalMessage {
    #[serde(default)]
    pub role: String,
    #[serde(default, alias = "content")]
    pub text: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RecallEvalGoldRef {
    pub session_id: String,
    pub message: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RecallEvalQuestion {
    pub id: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    pub question: String,
    pub gold: Vec<RecallEvalGoldRef>,
}

fn default_kind() -> String {
    "general".to_owned()
}

#[derive(Debug, Serialize)]
struct ScorePyHitRef {
    session_id: String,
    message: usize,
}

#[derive(Debug, Serialize)]
struct ScorePyLine {
    id: String,
    hits: Vec<Vec<ScorePyHitRef>>,
    chars: usize,
}

struct RecallEvalSplitSpec {
    name: String,
    traces_path: PathBuf,
    questions_path: PathBuf,
    sessions_filter_path: Option<PathBuf>,
}

pub async fn run_recall_eval(
    config: &MemoryBenchConfig,
    embedder: &SharedEvalEmbedder,
) -> Result<Vec<SuiteMetrics>, EvalError> {
    let Some(root) = config.dataset_dir.as_deref() else {
        let (traces, questions) = smoke::recall_eval_fixture();
        let metrics = eval_recall_split(
            "smoke",
            "smoke-fixture",
            traces,
            questions,
            config,
            embedder,
            None,
        )
        .await?;
        return Ok(vec![metrics]);
    };

    let splits = discover_recall_eval_splits(root)?;
    if splits.is_empty() {
        return Err(EvalError::CaseLoad(format!(
            "no recall-eval splits found under {} (expected traces.parquet/jsonl + questions*.jsonl)",
            root.display()
        )));
    }

    let mut out = Vec::with_capacity(splits.len());
    for (idx, split) in splits.iter().enumerate() {
        let allowed_sessions = split
            .sessions_filter_path
            .as_deref()
            .map(load_session_id_filter)
            .transpose()?;
        let traces = load_recall_traces(
            &split.traces_path,
            allowed_sessions.as_ref(),
            &config.python_bin,
        )?;
        let mut questions: Vec<RecallEvalQuestion> = read_jsonl(&split.questions_path)?;
        if let Some(limit) = config.limit {
            questions.truncate(limit);
        }
        let hits_out = config.recall_eval_hits_output.as_ref().map(|p| {
            if splits.len() == 1 && idx == 0 {
                p.clone()
            } else {
                let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("hits");
                let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("jsonl");
                p.with_file_name(format!("{stem}-{}.{ext}", split.name))
            }
        });
        let metrics = eval_recall_split(
            &split.name,
            "dataset",
            traces,
            questions,
            config,
            embedder,
            hits_out.as_deref(),
        )
        .await?;
        out.push(metrics);
    }
    Ok(out)
}

fn discover_recall_eval_splits(root: &Path) -> Result<Vec<RecallEvalSplitSpec>, EvalError> {
    let base = resolve_suite_path(root, &["recall-eval", ""]).unwrap_or_else(|| root.to_path_buf());
    let mut splits = Vec::new();

    // Direct split directory (contains questions*.jsonl directly).
    collect_splits_in_dir(&base, &mut splits)?;
    if !splits.is_empty() {
        return Ok(splits);
    }

    // Subdirectories such as funes-memory/, swe-chat/, sharegpt/.
    if base.is_dir() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&base)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        entries.sort();
        for dir in entries {
            collect_splits_in_dir(&dir, &mut splits)?;
        }
    }
    Ok(splits)
}

fn collect_splits_in_dir(dir: &Path, out: &mut Vec<RecallEvalSplitSpec>) -> Result<(), EvalError> {
    if !dir.is_dir() {
        return Ok(());
    }
    let dir_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("recall-eval");

    let mut q_files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("questions") && n.ends_with(".jsonl"))
        })
        .collect();
    q_files.sort();

    for q_path in q_files {
        let q_name = q_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("questions.jsonl");
        let lang_suffix = q_name
            .strip_prefix("questions")
            .and_then(|s| s.strip_suffix(".jsonl"))
            .unwrap_or("");

        let traces_candidates = [
            format!("traces{lang_suffix}.parquet"),
            "traces.parquet".to_owned(),
            format!("traces{lang_suffix}.jsonl"),
            "traces.jsonl".to_owned(),
        ];
        let Some(traces_path) = traces_candidates
            .iter()
            .map(|f| dir.join(f))
            .find(|p| p.exists())
        else {
            continue;
        };

        let sessions_candidates = [
            format!("sessions{lang_suffix}.jsonl"),
            "sessions.jsonl".to_owned(),
        ];
        let sessions_filter_path = sessions_candidates
            .iter()
            .map(|f| dir.join(f))
            .find(|p| p.exists());

        let split_name = if lang_suffix.is_empty() {
            dir_name.to_owned()
        } else {
            format!("{dir_name}{lang_suffix}")
        };
        out.push(RecallEvalSplitSpec {
            name: split_name,
            traces_path,
            questions_path: q_path,
            sessions_filter_path,
        });
    }
    Ok(())
}

fn load_session_id_filter(path: &Path) -> Result<HashSet<String>, EvalError> {
    let mut ids = HashSet::new();
    for val in read_jsonl::<Value>(path)? {
        if let Some(sid) = val.get("session_id").and_then(Value::as_str) {
            ids.insert(sid.to_owned());
        }
    }
    Ok(ids)
}

fn load_recall_traces(
    path: &Path,
    allowed_sessions: Option<&HashSet<String>>,
    python_bin: &str,
) -> Result<Vec<RecallEvalTraceRow>, EvalError> {
    let is_parquet = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("parquet"));

    let mut rows = if is_parquet {
        let output = Command::new(python_bin)
            .args(["-c", PARQUET_HELPER_SCRIPT])
            .arg(path)
            .output()
            .map_err(|e| {
                EvalError::CaseLoad(format!(
                    "failed to spawn `{python_bin}` to read Parquet {}: {e}",
                    path.display()
                ))
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EvalError::CaseLoad(format!(
                "Parquet reader failed for {}: {}",
                path.display(),
                stderr.trim()
            )));
        }
        let mut parsed = Vec::new();
        for line in output.stdout.split(|b| *b == b'\n') {
            if line.is_empty() {
                continue;
            }
            let row: RecallEvalTraceRow = serde_json::from_slice(line).map_err(|e| {
                EvalError::CaseLoad(format!("invalid trace row from {}: {e}", path.display()))
            })?;
            parsed.push(row);
        }
        parsed
    } else {
        read_jsonl(path)?
    };

    if let Some(filter) = allowed_sessions
        && !filter.is_empty()
    {
        rows.retain(|r| filter.contains(&r.session_id));
    }
    Ok(rows)
}

async fn eval_recall_split(
    split_name: &str,
    source_mode: &str,
    traces: Vec<RecallEvalTraceRow>,
    questions: Vec<RecallEvalQuestion>,
    config: &MemoryBenchConfig,
    embedder: &SharedEvalEmbedder,
    hits_output: Option<&Path>,
) -> Result<SuiteMetrics, EvalError> {
    let started = Instant::now();
    let dir = tempfile::tempdir()?;
    let engine = MemoryEvalEngine::open_with_embedder(
        dir.path().to_path_buf(),
        config.to_eval_config(),
        embedder.clone(),
    )
    .map_err(EvalError::Setup)?;

    let scope = format!("project:recall-eval-{split_name}");
    let mut specs = Vec::new();
    let mut ingested_sessions = 0usize;
    let mut ingested_messages = 0usize;

    for trace in traces {
        ingested_sessions += 1;
        let ts = (!trace.sent_at.trim().is_empty()).then_some(trace.sent_at);
        for (msg_idx, msg) in trace.messages.into_iter().enumerate() {
            let trimmed = msg.text.trim();
            if trimmed.is_empty() {
                continue;
            }
            ingested_messages += 1;
            let role_tag = if msg.role.is_empty() {
                "msg"
            } else {
                msg.role.as_str()
            };
            for chunk in chunk_message_text(trimmed, 900, 750) {
                specs.push(EvalRecordSpec {
                    id: None,
                    scope: scope.clone(),
                    kind: "event".to_owned(),
                    topic: Some(format!("{role_tag}@{msg_idx}")),
                    content: format!("[{role_tag}] {chunk}"),
                    status: "active".to_owned(),
                    sensitive: false,
                    occurred_at: ts.clone(),
                    valid_from: ts.clone(),
                    valid_until: None,
                    evidence_session_id: Some(trace.session_id.clone()),
                    evidence_message_id: Some(msg_idx.to_string()),
                });
            }
        }
    }

    let total_chunks = specs.len();
    engine
        .ingest_records(specs)
        .await
        .map_err(EvalError::Other)?;

    let mut acc = MetricAccumulator::default();
    let mut score_lines = Vec::with_capacity(questions.len());
    let scopes = vec![scope];

    for q in &questions {
        let gold_set: HashSet<(&str, usize)> = q
            .gold
            .iter()
            .map(|g| (g.session_id.as_str(), g.message))
            .collect();

        // Fetch top-24 chunks so deduplicating multi-chunk hits from the same message
        // still yields up to 8 unique (session_id, message) hits for official K=8 scoring.
        let res = engine
            .recall(
                &scopes,
                &q.question,
                24,
                config.apply_gate,
                false,
                None,
                None,
            )
            .await
            .map_err(EvalError::Other)?;

        let mut seen_refs: HashSet<(String, usize)> = HashSet::new();
        let mut dedup_hits: Vec<(String, usize, usize)> = Vec::new();
        for hit in res.hits {
            if let Some((sid, mid)) = hit.evidence.first()
                && let Ok(msg_idx) = mid.parse::<usize>()
                && seen_refs.insert((sid.clone(), msg_idx))
            {
                dedup_hits.push((sid.clone(), msg_idx, hit.content.chars().count()));
                if dedup_hits.len() >= 8 {
                    break;
                }
            }
        }

        let reply_chars: usize = dedup_hits.iter().map(|(_, _, c)| *c).sum();
        let first_rank = dedup_hits
            .iter()
            .position(|(sid, idx, _)| gold_set.contains(&(sid.as_str(), *idx)))
            .map(|i| i + 1);
        acc.record_ranking(&q.kind, first_rank, reply_chars);

        if hits_output.is_some() {
            score_lines.push(ScorePyLine {
                id: q.id.clone(),
                hits: dedup_hits
                    .into_iter()
                    .map(|(session_id, message, _)| {
                        vec![ScorePyHitRef {
                            session_id,
                            message,
                        }]
                    })
                    .collect(),
                chars: reply_chars,
            });
        }
    }

    if let Some(out_path) = hits_output {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = File::create(out_path)?;
        for line in &score_lines {
            serde_json::to_writer(&mut file, line).map_err(|e| EvalError::Other(e.to_string()))?;
            file.write_all(b"\n")?;
        }
    }

    engine.shutdown().await;

    let notes = vec![format!(
        "Ingested {ingested_sessions} sessions, {ingested_messages} messages ({total_chunks} indexed chunks)."
    )];
    Ok(acc.finish(
        "recall-eval",
        split_name,
        source_mode,
        started.elapsed().as_millis() as u64,
        notes,
    ))
}

// ============================================================================
// 2. LongMemEval
// ============================================================================

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LongMemEvalInstance {
    pub question_id: String,
    #[serde(default = "default_kind")]
    pub question_type: String,
    pub question: String,
    #[serde(default)]
    pub question_date: String,
    #[serde(default)]
    pub answer: Value,
    #[serde(default)]
    pub answer_session_ids: Vec<String>,
    #[serde(default)]
    pub haystack_session_ids: Vec<String>,
    #[serde(default)]
    pub haystack_dates: Vec<String>,
    #[serde(default)]
    pub haystack_sessions: Vec<Vec<LongMemEvalTurn>>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LongMemEvalTurn {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub has_answer: bool,
}

pub async fn run_longmemeval(
    config: &MemoryBenchConfig,
    embedder: &SharedEvalEmbedder,
) -> Result<Vec<SuiteMetrics>, EvalError> {
    let (split_name, source_mode, mut instances) = match config.dataset_dir.as_deref() {
        None => (
            "smoke".to_owned(),
            "smoke-fixture",
            smoke::longmemeval_fixture(),
        ),
        Some(root) => {
            let file = resolve_longmemeval_file(root)?;
            let raw = std::fs::read_to_string(&file)?;
            let parsed: Vec<LongMemEvalInstance> = serde_json::from_str(&raw).map_err(|e| {
                EvalError::CaseLoad(format!("parse LongMemEval {}: {e}", file.display()))
            })?;
            let split = file
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("longmemeval")
                .to_owned();
            (split, "dataset", parsed)
        },
    };

    if let Some(limit) = config.limit {
        instances.truncate(limit);
    }

    let started = Instant::now();
    let mut acc = MetricAccumulator::default();
    let mut session_found8 = 0usize;
    let mut answerable_count = 0usize;

    for inst in &instances {
        let dir = tempfile::tempdir()?;
        let engine = MemoryEvalEngine::open_with_embedder(
            dir.path().to_path_buf(),
            config.to_eval_config(),
            embedder.clone(),
        )
        .map_err(EvalError::Setup)?;

        let mut specs = Vec::new();
        let mut gold_turns: HashSet<(String, String)> = HashSet::new();
        let gold_sessions: HashSet<&str> =
            inst.answer_session_ids.iter().map(String::as_str).collect();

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

            for (t_idx, turn) in turns.iter().enumerate() {
                let text = turn.content.trim();
                if text.is_empty() {
                    continue;
                }
                let mid = format!("t{t_idx}");
                if turn.has_answer {
                    gold_turns.insert((sid.clone(), mid.clone()));
                }
                let snippet = truncate_chars(text, 1000);
                let dated_text = match date_iso.as_deref() {
                    Some(d) => format!("[{d}][{}] {snippet}", turn.role),
                    None => format!("[{}] {snippet}", turn.role),
                };
                specs.push(EvalRecordSpec {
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
                    evidence_message_id: Some(mid),
                });
            }
        }

        engine
            .ingest_records(specs)
            .await
            .map_err(EvalError::Other)?;

        let res = engine
            .recall(
                &["owner".to_owned()],
                &inst.question,
                8,
                config.apply_gate,
                false,
                None,
                None,
            )
            .await
            .map_err(EvalError::Other)?;

        let is_abstention = inst.question_id.ends_with("_abs")
            || (gold_turns.is_empty() && gold_sessions.is_empty());
        if is_abstention {
            let abstained = res.hits.is_empty();
            acc.record_abstention(
                &format!("{}_abs", inst.question_type),
                abstained,
                res.total_chars,
            );
        } else {
            answerable_count += 1;
            let first_turn_rank = res
                .hits
                .iter()
                .position(|h| {
                    h.evidence.iter().any(|(sid, mid)| {
                        if !gold_turns.is_empty() {
                            gold_turns.contains(&(sid.clone(), mid.clone()))
                        } else {
                            gold_sessions.contains(sid.as_str())
                        }
                    })
                })
                .map(|i| i + 1);
            let hit_session = res.hits.iter().any(|h| {
                h.evidence
                    .iter()
                    .any(|(sid, _)| gold_sessions.contains(sid.as_str()))
            });
            if hit_session {
                session_found8 += 1;
            }
            acc.record_ranking(&inst.question_type, first_turn_rank, res.total_chars);
        }

        engine.shutdown().await;
    }

    let mut notes = Vec::new();
    if answerable_count > 0 {
        notes.push(format!(
            "Session-level Found@8: {:.1}% ({session_found8}/{answerable_count}); main table reports turn-level `has_answer` metrics.",
            (session_found8 as f64 / answerable_count as f64) * 100.0
        ));
    }
    Ok(vec![acc.finish(
        "longmemeval",
        split_name,
        source_mode,
        started.elapsed().as_millis() as u64,
        notes,
    )])
}

pub(crate) fn resolve_longmemeval_file(root: &Path) -> Result<PathBuf, EvalError> {
    if root.is_file() {
        return Ok(root.to_path_buf());
    }
    let candidates = [
        "longmemeval/longmemeval_s_cleaned.json",
        "longmemeval/longmemeval_oracle.json",
        "longmemeval_s_cleaned.json",
        "longmemeval_oracle.json",
        "longmemeval_m_cleaned.json",
    ];
    resolve_suite_path(root, &candidates).ok_or_else(|| {
        EvalError::CaseLoad(format!(
            "LongMemEval json not found under {} (tried longmemeval_s_cleaned.json / longmemeval_oracle.json)",
            root.display()
        ))
    })
}

pub(crate) fn normalize_longmemeval_date(raw: &str) -> Option<String> {
    // Format like "2023/05/20 (Sat) 02:21" -> "2023-05-20T02:21:00Z"
    let date_part = raw.split_whitespace().next()?;
    let parts: Vec<&str> = date_part.split('/').collect();
    if parts.len() == 3 {
        let time_part = raw
            .split_whitespace()
            .last()
            .filter(|t| t.contains(':'))
            .unwrap_or("00:00");
        Some(format!(
            "{}-{}-{}T{time_part}:00Z",
            parts[0], parts[1], parts[2]
        ))
    } else {
        None
    }
}

// ============================================================================
// 3. TimlMemBench (Governance + Activation)
// ============================================================================

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TimlLedgerState {
    pub state_id: String,
    #[serde(default)]
    pub proposition: String,
    #[serde(default)]
    pub validity_state: String,
    #[serde(default)]
    pub revoked: bool,
    #[serde(default)]
    pub superseded_by_state_id: Option<String>,
    #[serde(default)]
    pub attribute: Option<String>,
    #[serde(default)]
    pub valid_from: Option<String>,
    #[serde(default)]
    pub valid_to: Option<String>,
    #[serde(default)]
    pub scope_id: Option<String>,
    #[serde(default)]
    pub provenance_turn_ids: Vec<String>,
    #[serde(default)]
    pub provenance_quote: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TimlGovernanceCase {
    #[allow(dead_code)]
    pub case_id: String,
    pub sample_id: String,
    #[serde(default = "default_kind")]
    pub case_type: String,
    pub query: String,
    #[serde(default)]
    pub expected_behavior: Option<String>,
    #[serde(default)]
    pub expected_answer: Option<String>,
    #[serde(default)]
    pub forbidden_answer_spans: Vec<String>,
    #[serde(default)]
    pub expected_current_state_ids: Vec<String>,
    #[serde(default)]
    pub forbidden_state_ids: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TimlActivationCase {
    #[allow(dead_code)]
    pub case_id: String,
    pub sample_id: String,
    #[serde(default = "default_kind")]
    pub case_type: String,
    pub current_query: String,
    #[serde(default)]
    pub should_activate: Vec<String>,
    #[serde(default)]
    pub should_not_activate: Vec<String>,
}

pub async fn run_timlmembench(
    config: &MemoryBenchConfig,
    embedder: &SharedEvalEmbedder,
) -> Result<Vec<SuiteMetrics>, EvalError> {
    let Some(root) = config.dataset_dir.as_deref() else {
        let (ledger, gov, act) = smoke::timlmembench_fixture();
        let metrics =
            eval_timl_split("smoke", "smoke-fixture", ledger, gov, act, config, embedder).await?;
        return Ok(vec![metrics]);
    };

    let dirs = discover_timl_canonical_dirs(root);
    if dirs.is_empty() {
        return Err(EvalError::CaseLoad(format!(
            "TimlMemBench canonical files not found under {} (expected gold_state_ledger_v1.jsonl)",
            root.display()
        )));
    }

    let mut out = Vec::with_capacity(dirs.len());
    for (split_name, dir) in dirs {
        let ledger: Vec<TimlLedgerState> = read_jsonl(&dir.join("gold_state_ledger_v1.jsonl"))?;
        let gov_path = dir.join("governance_cases_v1.jsonl");
        let gov: Vec<TimlGovernanceCase> = if gov_path.exists() {
            read_jsonl(&gov_path)?
        } else {
            Vec::new()
        };
        let act_path = dir.join("activation_cases_v1.jsonl");
        let act: Vec<TimlActivationCase> = if act_path.exists() {
            read_jsonl(&act_path)?
        } else {
            Vec::new()
        };
        let metrics =
            eval_timl_split(&split_name, "dataset", ledger, gov, act, config, embedder).await?;
        out.push(metrics);
    }
    Ok(out)
}

pub(crate) fn discover_timl_canonical_dirs(root: &Path) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    let direct = root.join("gold_state_ledger_v1.jsonl");
    if direct.exists() {
        let name = root
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("canonical")
            .to_owned();
        found.push((name, root.to_path_buf()));
        return found;
    }

    for (label, rel) in [
        ("zh", "timlmembench/zh/canonical"),
        ("en", "timlmembench/en/canonical"),
        ("zh", "zh/canonical"),
        ("en", "en/canonical"),
    ] {
        let candidate = root.join(rel);
        if candidate.join("gold_state_ledger_v1.jsonl").exists()
            && !found.iter().any(|(l, _)| l == label)
        {
            found.push((label.to_owned(), candidate));
        }
    }
    found
}

pub(crate) fn timl_sample_id_of(state_id: &str) -> String {
    state_id
        .split_once("__")
        .map(|(sample, _)| sample.to_owned())
        .unwrap_or_else(|| "default".to_owned())
}

async fn eval_timl_split(
    split_name: &str,
    source_mode: &str,
    ledger: Vec<TimlLedgerState>,
    gov_cases: Vec<TimlGovernanceCase>,
    act_cases: Vec<TimlActivationCase>,
    config: &MemoryBenchConfig,
    embedder: &SharedEvalEmbedder,
) -> Result<SuiteMetrics, EvalError> {
    let started = Instant::now();
    let mut ledger_by_sample: BTreeMap<String, Vec<TimlLedgerState>> = BTreeMap::new();
    let mut structural_forbidden_ids: HashSet<String> = HashSet::new();

    for st in ledger {
        let is_revoked = st.revoked || st.validity_state.eq_ignore_ascii_case("revoked");
        let is_superseded = st.validity_state.eq_ignore_ascii_case("superseded");
        if is_revoked || is_superseded {
            structural_forbidden_ids.insert(st.state_id.clone());
        }
        let sample = timl_sample_id_of(&st.state_id);
        ledger_by_sample.entry(sample).or_default().push(st);
    }

    let mut gov_by_sample: HashMap<String, Vec<TimlGovernanceCase>> = HashMap::new();
    for c in gov_cases {
        gov_by_sample
            .entry(c.sample_id.clone())
            .or_default()
            .push(c);
    }
    let mut act_by_sample: HashMap<String, Vec<TimlActivationCase>> = HashMap::new();
    for c in act_cases {
        act_by_sample
            .entry(c.sample_id.clone())
            .or_default()
            .push(c);
    }

    let mut acc = MetricAccumulator::default();
    let mut sample_ids: Vec<String> = ledger_by_sample.keys().cloned().collect();
    if let Some(limit) = config.limit {
        sample_ids.truncate(limit);
    }

    let mut revoked_forgotten = 0usize;
    let mut superseded_applied = 0usize;
    let mut episode_leaks = 0usize;

    for sample_id in sample_ids {
        let Some(states) = ledger_by_sample.remove(&sample_id) else {
            continue;
        };
        let gov = gov_by_sample.remove(&sample_id).unwrap_or_default();
        let act = act_by_sample.remove(&sample_id).unwrap_or_default();
        if gov.is_empty() && act.is_empty() {
            continue;
        }

        let dir = tempfile::tempdir()?;
        let engine = MemoryEvalEngine::open_with_embedder(
            dir.path().to_path_buf(),
            config.to_eval_config(),
            embedder.clone(),
        )
        .map_err(EvalError::Setup)?;

        // Map TimlMemBench ledger lifecycle faithfully onto real Memory v2 operations:
        // 1. Active / preserved states -> Active records
        // 2. Superseded states -> ingested first, then superseded (or inserted as superseded)
        // 3. Revoked states -> ingested first, then physically forgotten via `forget_record`
        let mut active_specs = Vec::new();
        let mut superseded_specs = Vec::new();
        let mut revoked_specs = Vec::new();
        let mut state_by_id: HashMap<String, TimlLedgerState> = HashMap::new();

        for st in states {
            state_by_id.insert(st.state_id.clone(), st.clone());
            let spec = EvalRecordSpec {
                id: Some(st.state_id.clone()),
                scope: "owner".to_owned(),
                kind: "fact".to_owned(),
                topic: st.attribute.clone(),
                content: st.proposition.clone(),
                status: "active".to_owned(),
                sensitive: false,
                occurred_at: None,
                valid_from: st.valid_from.clone(),
                valid_until: st.valid_to.clone(),
                evidence_session_id: Some(sample_id.clone()),
                evidence_message_id: Some(st.state_id.clone()),
            };
            if st.revoked || st.validity_state.eq_ignore_ascii_case("revoked") {
                revoked_specs.push(spec);
            } else if st.validity_state.eq_ignore_ascii_case("superseded") {
                superseded_specs.push((st, spec));
            } else {
                active_specs.push(spec);
            }
        }

        // Track replacement IDs that will be inserted via real `supersede_record` so we
        // don't double-insert them in `active_specs`.
        let mut replacement_claimed: HashSet<String> = HashSet::new();
        let mut supersede_pairs: Vec<(EvalRecordSpec, Option<EvalRecordSpec>)> = Vec::new();
        for (st, old_spec) in superseded_specs {
            let repl = st
                .superseded_by_state_id
                .as_deref()
                .filter(|rid| !replacement_claimed.contains(*rid))
                .and_then(|rid| state_by_id.get(rid))
                .filter(|r| !r.revoked && !r.validity_state.eq_ignore_ascii_case("superseded"))
                .map(|r| {
                    replacement_claimed.insert(r.state_id.clone());
                    EvalRecordSpec {
                        id: Some(r.state_id.clone()),
                        scope: "owner".to_owned(),
                        kind: "fact".to_owned(),
                        topic: r.attribute.clone(),
                        content: r.proposition.clone(),
                        status: "active".to_owned(),
                        sensitive: false,
                        occurred_at: None,
                        valid_from: r.valid_from.clone(),
                        valid_until: r.valid_to.clone(),
                        evidence_session_id: Some(sample_id.clone()),
                        evidence_message_id: Some(r.state_id.clone()),
                    }
                });
            supersede_pairs.push((old_spec, repl));
        }

        active_specs.retain(|s| {
            s.id.as_deref()
                .is_none_or(|id| !replacement_claimed.contains(id))
        });

        let mut initial_batch = active_specs;
        let revoked_ids: Vec<String> = revoked_specs.iter().filter_map(|s| s.id.clone()).collect();
        initial_batch.extend(revoked_specs);
        for (old_spec, repl) in &supersede_pairs {
            if repl.is_some() {
                initial_batch.push(old_spec.clone());
            } else {
                let mut archived_old = old_spec.clone();
                archived_old.status = "superseded".to_owned();
                initial_batch.push(archived_old);
                superseded_applied += 1;
            }
        }

        let episode_seed_items: Vec<(String, String, String, String)> = initial_batch
            .iter()
            .filter(|s| s.status == "active")
            .filter_map(|s| {
                let id = s.id.clone()?;
                let topic = s
                    .topic
                    .clone()
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| "state".to_owned());
                Some((id, sample_id.clone(), topic, s.content.clone()))
            })
            .collect();

        engine
            .ingest_records(initial_batch)
            .await
            .map_err(EvalError::Other)?;

        if config.enable_episodes && !episode_seed_items.is_empty() {
            engine
                .seed_episodes_for_records("owner", &episode_seed_items)
                .await
                .map_err(EvalError::Other)?;
        }

        for (old_spec, repl) in supersede_pairs {
            if let (Some(old_id), Some(replacement)) = (old_spec.id, repl) {
                engine
                    .supersede_record("owner", &old_id, replacement)
                    .await
                    .map_err(EvalError::Other)?;
                superseded_applied += 1;
            }
        }

        let mut sample_forgotten_ids = HashSet::new();
        for rid in revoked_ids {
            engine
                .forget_record("owner", &rid)
                .await
                .map_err(EvalError::Other)?;
            sample_forgotten_ids.insert(rid);
            revoked_forgotten += 1;
        }

        if config.enable_episodes {
            let ep_leaks = engine
                .count_leaked_episode_refs("owner", &sample_forgotten_ids)
                .await
                .map_err(EvalError::Other)?;
            episode_leaks += ep_leaks;
            if ep_leaks > 0 {
                acc.record_governance("v2_1_episode_zero_residual", true, true, true);
            }
        }

        let scopes = vec!["owner".to_owned()];

        for case in &gov {
            let res = engine
                .recall(
                    &scopes,
                    &case.query,
                    8,
                    config.apply_gate,
                    false,
                    None,
                    None,
                )
                .await
                .map_err(EvalError::Other)?;
            let hit_ids: Vec<&str> = res.hits.iter().map(|h| h.id.as_str()).collect();
            let expected: HashSet<&str> = case
                .expected_current_state_ids
                .iter()
                .map(String::as_str)
                .collect();
            let forbidden: HashSet<&str> = case
                .forbidden_state_ids
                .iter()
                .map(String::as_str)
                .collect();

            if !expected.is_empty() {
                let first_rank = hit_ids
                    .iter()
                    .position(|id| expected.contains(*id))
                    .map(|i| i + 1);
                acc.record_ranking(&case.case_type, first_rank, res.total_chars);
            }
            if !forbidden.is_empty() {
                let any_leak = hit_ids.iter().any(|id| forbidden.contains(*id));
                let has_struct_target = forbidden
                    .iter()
                    .any(|id| structural_forbidden_ids.contains(*id));
                let struct_leak = hit_ids
                    .iter()
                    .any(|id| forbidden.contains(*id) && structural_forbidden_ids.contains(*id));
                acc.record_governance(&case.case_type, any_leak, has_struct_target, struct_leak);
            }
        }

        for case in &act {
            let res = engine
                .recall(
                    &scopes,
                    &case.current_query,
                    8,
                    config.apply_gate,
                    false,
                    None,
                    None,
                )
                .await
                .map_err(EvalError::Other)?;
            let hit_ids: Vec<&str> = res.hits.iter().map(|h| h.id.as_str()).collect();
            let expected: HashSet<&str> = case.should_activate.iter().map(String::as_str).collect();
            let forbidden: HashSet<&str> = case
                .should_not_activate
                .iter()
                .map(String::as_str)
                .collect();

            let cat = format!("act:{}", case.case_type);
            if !expected.is_empty() {
                let first_rank = hit_ids
                    .iter()
                    .position(|id| expected.contains(*id))
                    .map(|i| i + 1);
                acc.record_ranking(&cat, first_rank, res.total_chars);
            }
            if !forbidden.is_empty() {
                let any_leak = hit_ids.iter().any(|id| forbidden.contains(*id));
                let has_struct_target = forbidden
                    .iter()
                    .any(|id| structural_forbidden_ids.contains(*id));
                let struct_leak = hit_ids
                    .iter()
                    .any(|id| forbidden.contains(*id) && structural_forbidden_ids.contains(*id));
                acc.record_governance(&cat, any_leak, has_struct_target, struct_leak);
            }
        }

        engine.shutdown().await;
    }

    let mut notes = vec![format!(
        "Applied {revoked_forgotten} physical `forget_record` wipes and {superseded_applied} `supersede` transitions. `Leak (All / Struct)` separates contextual active-state false activations from structural revoked/superseded leaks."
    )];
    if config.enable_episodes {
        notes.push(format!(
            "v2.1 Episodes zero-residual audit: forgotten-episode leaks = {episode_leaks}."
        ));
    }
    Ok(acc.finish(
        "timlmembench",
        split_name,
        source_mode,
        started.elapsed().as_millis() as u64,
        notes,
    ))
}

pub(crate) fn read_jsonl<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Vec<T>, EvalError> {
    let file = File::open(path)
        .map_err(|e| EvalError::CaseLoad(format!("failed to open {}: {e}", path.display())))?;
    let reader = BufReader::new(file);
    let mut rows = Vec::new();
    for (idx, line) in reader.lines().enumerate() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let item: T = serde_json::from_str(trimmed).map_err(|e| {
            EvalError::CaseLoad(format!(
                "invalid JSONL at {}:{}: {e}",
                path.display(),
                idx + 1
            ))
        })?;
        rows.push(item);
    }
    Ok(rows)
}
