//! P1 Memory v2 benchmark suites (Chinese, personalization, group chat, fast regression):
//! 1. `LoCoMo` (4 QA categories + category-5 adversarial abstention)
//! 2. `PerLTQA` (Chinese personal `owner` & `person` memory with cross-person scope isolation)
//! 3. `GroupAssistBench` (Chinese group chat with strict `cut_idx` & `(#N)` turn anchors)
//! 4. `PAL-Bench` (`Mem-PAL` Chinese preference & situation matching)

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    time::Instant,
};

use serde::Deserialize;
use serde_json::Value;

use super::{
    MemoryBenchConfig, MemoryEvalError as EvalError, MetricAccumulator, SuiteMetrics,
    harness::{EvalRecordSpec, MemoryEvalEngine, SharedEvalEmbedder},
    p0::read_jsonl,
    resolve_suite_path, smoke, truncate_chars,
};

// ============================================================================
// 1. LoCoMo
// ============================================================================

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LocomoSample {
    pub sample_id: String,
    pub conversation: serde_json::Map<String, Value>,
    #[serde(default)]
    pub qa: Vec<LocomoQa>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LocomoQa {
    pub question: String,
    #[serde(default)]
    pub answer: Option<Value>,
    #[serde(default)]
    pub adversarial_answer: Option<Value>,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub category: u8,
}

pub async fn run_locomo(
    config: &MemoryBenchConfig,
    embedder: &SharedEvalEmbedder,
) -> Result<Vec<SuiteMetrics>, EvalError> {
    let (split_name, source_mode, mut samples) = match config.dataset_dir.as_deref() {
        None => ("smoke".to_owned(), "smoke-fixture", smoke::locomo_fixture()),
        Some(root) => {
            let file = resolve_locomo_file(root)?;
            let raw = std::fs::read_to_string(&file)?;
            let parsed: Vec<LocomoSample> = serde_json::from_str(&raw).map_err(|e| {
                EvalError::CaseLoad(format!("parse LoCoMo {}: {e}", file.display()))
            })?;
            ("locomo10".to_owned(), "dataset", parsed)
        },
    };

    if let Some(limit) = config.limit {
        samples.truncate(limit);
    }

    let started = Instant::now();
    let mut acc = MetricAccumulator::default();

    for sample in &samples {
        let dir = tempfile::tempdir()?;
        let engine = MemoryEvalEngine::open_with_embedder(
            dir.path().to_path_buf(),
            config.to_eval_config(),
            embedder.clone(),
        )
        .map_err(EvalError::Setup)?;

        let mut session_nums: Vec<usize> = sample
            .conversation
            .keys()
            .filter_map(|k| k.strip_prefix("session_")?.parse::<usize>().ok())
            .collect();
        session_nums.sort_unstable();

        let mut specs = Vec::new();
        for num in session_nums {
            let key = format!("session_{num}");
            let date_key = format!("session_{num}_date_time");
            let date_str = sample
                .conversation
                .get(&date_key)
                .and_then(Value::as_str)
                .map(str::to_owned);
            let Some(turns) = sample.conversation.get(&key).and_then(Value::as_array) else {
                continue;
            };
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
                let content = match date_str.as_deref() {
                    Some(d) => format!("[{d}] {speaker}: {text}"),
                    None => format!("{speaker}: {text}"),
                };
                specs.push(EvalRecordSpec {
                    id: None,
                    scope: "owner".to_owned(),
                    kind: "event".to_owned(),
                    topic: Some(format!("{speaker}@{dia_id}")),
                    content: truncate_chars(&content, 1000),
                    status: "active".to_owned(),
                    sensitive: false,
                    occurred_at: None,
                    valid_from: None,
                    valid_until: None,
                    evidence_session_id: Some(sample.sample_id.clone()),
                    evidence_message_id: Some(dia_id),
                });
            }
        }

        engine
            .ingest_records(specs)
            .await
            .map_err(EvalError::Other)?;

        let scopes = vec!["owner".to_owned()];
        for qa in &sample.qa {
            let res = engine
                .recall(
                    &scopes,
                    &qa.question,
                    8,
                    config.apply_gate,
                    false,
                    None,
                    None,
                )
                .await
                .map_err(EvalError::Other)?;

            let cat_name = locomo_category_name(qa.category);
            if qa.category == 5 {
                // Category 5 = adversarial / unanswerable
                let abstained = res.hits.is_empty();
                acc.record_abstention(cat_name, abstained, res.total_chars);
            } else {
                let gold: HashSet<String> = qa
                    .evidence
                    .iter()
                    .flat_map(|e| e.split([';', ',']))
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
                let first_rank = res
                    .hits
                    .iter()
                    .position(|h| h.evidence.iter().any(|(_, mid)| gold.contains(mid)))
                    .map(|i| i + 1);
                acc.record_ranking(cat_name, first_rank, res.total_chars);
            }
        }

        engine.shutdown().await;
    }

    Ok(vec![acc.finish(
        "locomo",
        split_name,
        source_mode,
        started.elapsed().as_millis() as u64,
        vec!["Category 5 (`adversarial`) evaluates gated abstention accuracy.".to_owned()],
    )])
}

pub(crate) fn resolve_locomo_file(root: &Path) -> Result<PathBuf, EvalError> {
    if root.is_file() {
        return Ok(root.to_path_buf());
    }
    resolve_suite_path(root, &["locomo/locomo10.json", "locomo10.json"]).ok_or_else(|| {
        EvalError::CaseLoad(format!("locomo10.json not found under {}", root.display()))
    })
}

/// Converts LoCoMo session timestamps like `"1:56 pm on 8 May, 2023"` into RFC3339 UTC
/// (`"2023-05-08T13:56:00Z"`).
pub(crate) fn normalize_locomo_date(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let (time_part, date_part) = trimmed.split_once(" on ")?;
    let date_clean = date_part.replace(',', "");
    let d_tokens: Vec<&str> = date_clean.split_whitespace().collect();
    if d_tokens.len() < 3 {
        return None;
    }
    let day: u32 = d_tokens[0].parse().ok()?;
    let month: u32 = match d_tokens[1].to_ascii_lowercase().as_str() {
        "jan" | "january" => 1,
        "feb" | "february" => 2,
        "mar" | "march" => 3,
        "apr" | "april" => 4,
        "may" => 5,
        "jun" | "june" => 6,
        "jul" | "july" => 7,
        "aug" | "august" => 8,
        "sep" | "sept" | "september" => 9,
        "oct" | "october" => 10,
        "nov" | "november" => 11,
        "dec" | "december" => 12,
        _ => return None,
    };
    let year: u32 = d_tokens[2].parse().ok()?;

    let t_tokens: Vec<&str> = time_part.split_whitespace().collect();
    let (mut hour, minute) = if let Some((h_str, m_str)) = t_tokens.first()?.split_once(':') {
        (h_str.parse::<u32>().ok()?, m_str.parse::<u32>().ok()?)
    } else {
        (12, 0)
    };
    if let Some(ampm) = t_tokens.get(1) {
        if ampm.eq_ignore_ascii_case("pm") && hour < 12 {
            hour += 12;
        } else if ampm.eq_ignore_ascii_case("am") && hour == 12 {
            hour = 0;
        }
    }
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:00Z"
    ))
}

fn locomo_category_name(cat: u8) -> &'static str {
    match cat {
        1 => "cat1_single_hop",
        2 => "cat2_temporal",
        3 => "cat3_open_domain",
        4 => "cat4_multi_hop",
        5 => "cat5_adversarial",
        _ => "other",
    }
}

// ============================================================================
// 2. PerLTQA (Chinese personal owner/person memory + cross-person isolation)
// ============================================================================

#[derive(Debug, Clone)]
pub(crate) struct PerltqaDataset {
    pub memories: Vec<Value>,
    pub qas: Vec<Value>,
}

pub async fn run_perltqa(
    config: &MemoryBenchConfig,
    embedder: &SharedEvalEmbedder,
) -> Result<Vec<SuiteMetrics>, EvalError> {
    let (split_name, source_mode, dataset) = match config.dataset_dir.as_deref() {
        None => (
            "smoke".to_owned(),
            "smoke-fixture",
            smoke::perltqa_fixture(),
        ),
        Some(root) => {
            let (mem_path, qa_path) = resolve_perltqa_files(root)?;
            let memories: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(&mem_path)?)
                .map_err(|e| {
                EvalError::CaseLoad(format!("parse {}: {e}", mem_path.display()))
            })?;
            let qas: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(&qa_path)?)
                .map_err(|e| EvalError::CaseLoad(format!("parse {}: {e}", qa_path.display())))?;
            ("zh".to_owned(), "dataset", PerltqaDataset { memories, qas })
        },
    };

    let started = Instant::now();
    let dir = tempfile::tempdir()?;
    let engine = MemoryEvalEngine::open_with_embedder(
        dir.path().to_path_buf(),
        config.to_eval_config(),
        embedder.clone(),
    )
    .map_err(EvalError::Setup)?;

    // Determine which protagonists appear in `qas` so `--limit` bounds work cleanly while still
    // keeping multiple characters inside the SAME DB to test cross-person scope isolation.
    let mut qa_entries: Vec<(String, String, Value)> = Vec::new();
    for entry in &dataset.qas {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        for (char_name, sections) in obj {
            let Some(sec_map) = sections.as_object() else {
                continue;
            };
            for (sec_name, sec_val) in sec_map {
                match sec_val {
                    Value::Array(arr) => {
                        for item in arr {
                            qa_entries.push((char_name.clone(), sec_name.clone(), item.clone()));
                        }
                    },
                    Value::Object(map) => {
                        for item_arr in map.values() {
                            if let Some(arr) = item_arr.as_array() {
                                for item in arr {
                                    qa_entries.push((
                                        char_name.clone(),
                                        sec_name.clone(),
                                        item.clone(),
                                    ));
                                }
                            }
                        }
                    },
                    _ => {},
                }
            }
        }
    }

    if let Some(limit) = config.limit {
        qa_entries.truncate(limit);
    }

    let needed_chars: HashSet<String> = qa_entries.iter().map(|(c, _, _)| c.clone()).collect();

    // Ingest all needed characters plus up to 3 distractor characters into distinct `person:perltqa:<id>` scopes.
    let mut specs = Vec::new();
    let mut char_scope_map: HashMap<String, String> = HashMap::new();
    let mut distractors_added = 0usize;

    for (idx, mem) in dataset.memories.iter().enumerate() {
        let Some(protagonist) = mem
            .get("profile")
            .and_then(|p| p.get("Protagonist"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if !needed_chars.contains(protagonist) {
            if distractors_added >= 3 {
                continue;
            }
            distractors_added += 1;
        }

        let scope = format!("person:perltqa:c{idx}");
        char_scope_map.insert(protagonist.to_owned(), scope.clone());

        if let Some(profile_obj) = mem.get("profile").and_then(Value::as_object) {
            for (k, v) in profile_obj {
                let val_str = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                if val_str.trim().is_empty() {
                    continue;
                }
                let label = perltqa_profile_label(k);
                specs.push(EvalRecordSpec {
                    id: None,
                    scope: scope.clone(),
                    kind: "fact".to_owned(),
                    topic: Some(format!("{label} {k}")),
                    content: format!("{protagonist} 的 {label}（{k}）：{val_str}"),
                    status: "active".to_owned(),
                    sensitive: false,
                    occurred_at: None,
                    valid_from: None,
                    valid_until: None,
                    evidence_session_id: Some(protagonist.to_owned()),
                    evidence_message_id: Some(format!("profile:{k}")),
                });
            }
        }

        if let Some(rels) = mem.get("social_relationship").and_then(Value::as_object) {
            for (rel_id, rel) in rels {
                let name = rel
                    .get("Supporting Characters")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let relation = rel
                    .get("Relationship")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let desc = rel.get("Description").and_then(Value::as_str).unwrap_or("");
                specs.push(EvalRecordSpec {
                    id: None,
                    scope: scope.clone(),
                    kind: "fact".to_owned(),
                    topic: Some(format!("rel_{rel_id}")),
                    content: format!("{protagonist} 与 {name}（{relation}）：{desc}"),
                    status: "active".to_owned(),
                    sensitive: false,
                    occurred_at: None,
                    valid_from: None,
                    valid_until: None,
                    evidence_session_id: Some(protagonist.to_owned()),
                    evidence_message_id: Some(rel_id.clone()),
                });
            }
        }

        if let Some(events) = mem.get("events").and_then(Value::as_object) {
            for (ev_id, ev) in events {
                let content = ev
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if content.is_empty() {
                    continue;
                }
                specs.push(EvalRecordSpec {
                    id: None,
                    scope: scope.clone(),
                    kind: "event".to_owned(),
                    topic: Some(ev_id.clone()),
                    content: truncate_chars(content, 1000),
                    status: "active".to_owned(),
                    sensitive: false,
                    occurred_at: None,
                    valid_from: None,
                    valid_until: None,
                    evidence_session_id: Some(protagonist.to_owned()),
                    evidence_message_id: Some(ev_id.clone()),
                });
            }
        }

        if let Some(dlgs) = mem.get("dialogues").and_then(Value::as_object) {
            for (dlg_id, dlg) in dlgs {
                let mut lines = Vec::new();
                if let Some(contents) = dlg.get("contents").and_then(Value::as_object) {
                    for (ts, arr) in contents {
                        if let Some(utts) = arr.as_array() {
                            let joined: Vec<&str> = utts.iter().filter_map(Value::as_str).collect();
                            lines.push(format!("[{ts}] {}", joined.join(" ")));
                        }
                    }
                }
                let text = lines.join("\n");
                if text.trim().is_empty() {
                    continue;
                }
                specs.push(EvalRecordSpec {
                    id: None,
                    scope: scope.clone(),
                    kind: "event".to_owned(),
                    topic: Some(dlg_id.clone()),
                    content: truncate_chars(&text, 1000),
                    status: "active".to_owned(),
                    sensitive: false,
                    occurred_at: None,
                    valid_from: None,
                    valid_until: None,
                    evidence_session_id: Some(protagonist.to_owned()),
                    evidence_message_id: Some(dlg_id.clone()),
                });
            }
        }
    }

    let total_records = specs.len();
    engine
        .ingest_records(specs)
        .await
        .map_err(EvalError::Other)?;

    let mut acc = MetricAccumulator::default();
    for (char_name, sec_name, item) in &qa_entries {
        let Some(scope) = char_scope_map.get(char_name) else {
            continue;
        };
        let Some(question) = item.get("Question").and_then(Value::as_str) else {
            continue;
        };
        let ref_mem = item
            .get("Reference Memory")
            .and_then(Value::as_str)
            .unwrap_or("");
        let gold_refs = parse_perltqa_ref_ids(sec_name, ref_mem);
        let anchors = extract_perltqa_anchors(item);

        let res = engine
            .recall(
                std::slice::from_ref(scope),
                question,
                8,
                config.apply_gate,
                false,
                None,
                None,
            )
            .await
            .map_err(EvalError::Other)?;

        // Structural scope isolation check: no hit may belong to another protagonist's scope.
        let cross_person_leak = res.hits.iter().any(|h| h.scope != *scope);
        acc.record_governance(sec_name, cross_person_leak, true, cross_person_leak);

        let first_rank = res
            .hits
            .iter()
            .position(|h| {
                let ref_match = h
                    .evidence
                    .iter()
                    .any(|(_, mid)| gold_refs.contains(mid.as_str()));
                let anchor_match = !anchors.is_empty()
                    && anchors
                        .iter()
                        .any(|a| !a.is_empty() && h.content.contains(a.as_str()));
                ref_match || anchor_match
            })
            .map(|i| i + 1);
        acc.record_ranking(sec_name, first_rank, res.total_chars);
    }

    engine.shutdown().await;

    let notes = vec![format!(
        "Ingested {total_records} memories across {} isolated `person:perltqa:*` scopes; `Leak (All / Struct)` verifies 0% cross-person leakage.",
        char_scope_map.len()
    )];
    Ok(vec![acc.finish(
        "perltqa",
        split_name,
        source_mode,
        started.elapsed().as_millis() as u64,
        notes,
    )])
}

fn resolve_perltqa_files(root: &Path) -> Result<(PathBuf, PathBuf), EvalError> {
    let mem = resolve_suite_path(
        root,
        &[
            "perltqa/perltmem.json",
            "perltqa/Dataset/zh/perltmem.json",
            "perltmem.json",
        ],
    );
    let qa = resolve_suite_path(
        root,
        &[
            "perltqa/perltqa.json",
            "perltqa/Dataset/zh/perltqa.json",
            "perltqa.json",
        ],
    );
    match (mem, qa) {
        (Some(m), Some(q)) => Ok((m, q)),
        _ => Err(EvalError::CaseLoad(format!(
            "PerLTQA perltmem.json + perltqa.json not found under {}",
            root.display()
        ))),
    }
}

fn perltqa_profile_label(key: &str) -> &str {
    match key {
        "Protagonist" => "姓名",
        "Gender" => "性别",
        "Nickname" => "昵称",
        "Title" => "头衔",
        "Age" => "年龄",
        "Occupation" => "职业",
        "Nationality" => "国籍",
        "Physical Characteristics" => "外貌特征",
        "Hobbies" => "爱好",
        "Achievements" => "成就",
        "Ethnic Background" => "民族",
        "Education Background" => "教育背景",
        "Employer" => "工作单位",
        "Awards" => "奖项",
        "Role Models" => "榜样",
        "Awards and Role Models" => "奖项与榜样",
        other => other,
    }
}

fn parse_perltqa_ref_ids(section: &str, raw: &str) -> HashSet<String> {
    let mut refs = HashSet::new();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return refs;
    }
    if section == "profile" {
        refs.insert(format!("profile:{trimmed}"));
    }
    // Reference Memory may be `'Gender'` or Python-list string `"['4_0_0', '4_0_1']"`
    let cleaned = trimmed.trim_matches(&['[', ']'][..]);
    for part in cleaned.split(',') {
        let token = part.trim().trim_matches(&['\'', '"', ' '][..]);
        if !token.is_empty() {
            refs.insert(token.to_owned());
            if section == "profile" {
                refs.insert(format!("profile:{token}"));
            }
        }
    }
    refs
}

fn extract_perltqa_anchors(item: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = item.get("Memory Anchors").and_then(Value::as_array) {
        for entry in arr {
            if let Some(map) = entry.as_object() {
                for key in map.keys() {
                    if !key.trim().is_empty() {
                        out.push(key.clone());
                    }
                }
            }
        }
    }
    out
}

// ============================================================================
// 3. GroupAssistBench (Chinese group chat with strict cut_idx & (#N) anchors)
// ============================================================================

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GroupAssistItem {
    #[allow(dead_code)]
    pub iid: String,
    #[serde(default)]
    pub kind: String,
    pub group: String,
    pub query: String,
    #[serde(default)]
    pub difficulty: String,
    pub cut_idx: usize,
    #[serde(default)]
    pub gt: String,
    #[serde(default)]
    pub gt_atoms: Vec<String>,
    #[serde(default)]
    pub criteria: Vec<Value>,
}

pub async fn run_groupassist(
    config: &MemoryBenchConfig,
    embedder: &SharedEvalEmbedder,
) -> Result<Vec<SuiteMetrics>, EvalError> {
    let (split_name, source_mode, contexts, mut items) = match config.dataset_dir.as_deref() {
        None => {
            let (ctx, its) = smoke::groupassist_fixture();
            ("smoke".to_owned(), "smoke-fixture", ctx, its)
        },
        Some(root) => {
            let (ctx_path, items_path) = resolve_groupassist_files(root)?;
            let raw_ctx = std::fs::read_to_string(&ctx_path)?;
            let ctx: HashMap<String, Vec<Vec<Value>>> = serde_json::from_str(&raw_ctx)
                .map_err(|e| EvalError::CaseLoad(format!("parse {}: {e}", ctx_path.display())))?;
            let its: Vec<GroupAssistItem> = read_jsonl(&items_path)?;
            ("zh-group".to_owned(), "dataset", ctx, its)
        },
    };

    if let Some(limit) = config.limit {
        items.truncate(limit);
    }

    let started = Instant::now();
    let mut by_group: BTreeMap<String, Vec<GroupAssistItem>> = BTreeMap::new();
    for item in items {
        by_group.entry(item.group.clone()).or_default().push(item);
    }

    let mut acc = MetricAccumulator::default();
    let mut total_turns_ingested = 0usize;

    for (group_id, mut group_items) in by_group {
        let Some(turns) = contexts.get(&group_id) else {
            continue;
        };
        // Sort by `cut_idx` ascending and ingest incrementally so future turns NEVER exist
        // in the DB when evaluating an item at `cut_idx`, while embedding each turn at most once.
        group_items.sort_by_key(|i| i.cut_idx);

        let dir = tempfile::tempdir()?;
        let engine = MemoryEvalEngine::open_with_embedder(
            dir.path().to_path_buf(),
            config.to_eval_config(),
            embedder.clone(),
        )
        .map_err(EvalError::Setup)?;

        let scope = format!("group:groupassist:{group_id}");
        let scopes = vec![scope.clone()];
        // `turn[0]` in GroupAssistBench can be 1-based or sparse (not contiguous with array index),
        // so advance by `turn_idx <= item.cut_idx` rather than array index to guarantee zero future turns.
        let mut cursor = 0usize;

        for item in &group_items {
            let mut batch = Vec::new();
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
                batch.push(EvalRecordSpec {
                    id: None,
                    scope: scope.clone(),
                    kind: "event".to_owned(),
                    topic: Some(format!("{speaker}#{turn_idx}")),
                    content: format!("[#{turn_idx}] {speaker}: {}", truncate_chars(text, 900)),
                    status: "active".to_owned(),
                    sensitive: false,
                    occurred_at: None,
                    valid_from: None,
                    valid_until: None,
                    evidence_session_id: Some(group_id.clone()),
                    evidence_message_id: Some(turn_idx.to_string()),
                });
            }
            total_turns_ingested += batch.len();
            if !batch.is_empty() {
                engine
                    .ingest_records(batch)
                    .await
                    .map_err(EvalError::Other)?;
            }

            let gold_turns = extract_groupassist_turn_anchors(&item.gt_atoms);
            let res = engine
                .recall(
                    &scopes,
                    &item.query,
                    8,
                    config.apply_gate,
                    false,
                    None,
                    None,
                )
                .await
                .map_err(EvalError::Other)?;

            // Enforce no future-turn leakage structurally (turn_idx must be <= cut_idx).
            let future_leak = res.hits.iter().any(|h| {
                h.evidence
                    .first()
                    .and_then(|(_, mid)| mid.parse::<usize>().ok())
                    .is_some_and(|t| t > item.cut_idx)
            });
            let cat = if !item.difficulty.is_empty() {
                item.difficulty.clone()
            } else if !item.kind.is_empty() {
                item.kind.clone()
            } else {
                "group".to_owned()
            };
            acc.record_governance(&cat, future_leak, true, future_leak);

            let first_rank = res
                .hits
                .iter()
                .position(|h| {
                    if !gold_turns.is_empty() {
                        h.evidence
                            .first()
                            .and_then(|(_, mid)| mid.parse::<usize>().ok())
                            .is_some_and(|t| gold_turns.contains(&t))
                    } else {
                        !item.gt.is_empty() && h.content.contains(item.gt.as_str())
                    }
                })
                .map(|i| i + 1);
            acc.record_ranking(&cat, first_rank, res.total_chars);
        }

        engine.shutdown().await;
    }

    let notes = vec![format!(
        "Incrementally ingested {total_turns_ingested} Chinese group-chat turns under strict `cut_idx` causal ordering; `Leak` checks 0% future-turn leakage."
    )];
    Ok(vec![acc.finish(
        "groupassist",
        split_name,
        source_mode,
        started.elapsed().as_millis() as u64,
        notes,
    )])
}

pub(crate) fn resolve_groupassist_files(root: &Path) -> Result<(PathBuf, PathBuf), EvalError> {
    let ctx = resolve_suite_path(
        root,
        &[
            "groupassist/contexts.json",
            "groupassist/dataset/contexts.json",
            "contexts.json",
        ],
    );
    let items = resolve_suite_path(
        root,
        &[
            "groupassist/items.jsonl",
            "groupassist/dataset/items.jsonl",
            "items.jsonl",
        ],
    );
    match (ctx, items) {
        (Some(c), Some(i)) => Ok((c, i)),
        _ => Err(EvalError::CaseLoad(format!(
            "GroupAssistBench contexts.json + items.jsonl not found under {}",
            root.display()
        ))),
    }
}

/// Parses `(#13)` or `(#42)` turn indices from `gt_atoms`.
fn extract_groupassist_turn_anchors(atoms: &[String]) -> HashSet<usize> {
    let mut out = HashSet::new();
    for atom in atoms {
        let mut rest = atom.as_str();
        while let Some(pos) = rest.find("(#") {
            let after = &rest[pos + 2..];
            let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<usize>() {
                out.insert(n);
            }
            rest = after;
        }
    }
    out
}

// ============================================================================
// 4. PAL-Bench (Mem-PAL Chinese preferences + situations)
// ============================================================================

#[derive(Debug, Clone)]
pub(crate) struct PalUserData {
    pub user_id: String,
    pub preferences: Vec<PalPreferenceEntry>,
    pub situations: Vec<PalSituationEntry>,
}

#[derive(Debug, Clone)]
pub(crate) struct PalPreferenceEntry {
    pub domain: String,
    pub req_id: String,
    pub requirement: String,
    pub pos: String,
    pub neg: String,
}

#[derive(Debug, Clone)]
pub(crate) struct PalSituationEntry {
    pub requirement_ids: Vec<String>,
    pub situation: String,
}

pub async fn run_pal_bench(
    config: &MemoryBenchConfig,
    embedder: &SharedEvalEmbedder,
) -> Result<Vec<SuiteMetrics>, EvalError> {
    let (split_name, source_mode, mut users) = match config.dataset_dir.as_deref() {
        None => (
            "smoke".to_owned(),
            "smoke-fixture",
            smoke::pal_bench_fixture(),
        ),
        Some(root) => {
            let parsed = load_pal_bench_dataset(root)?;
            ("mem-pal-zh".to_owned(), "dataset", parsed)
        },
    };

    if let Some(limit) = config.limit {
        users.truncate(limit);
    }

    let started = Instant::now();
    let mut acc = MetricAccumulator::default();
    let mut total_prefs = 0usize;

    for user in &users {
        if user.preferences.is_empty() || user.situations.is_empty() {
            continue;
        }
        let dir = tempfile::tempdir()?;
        let engine = MemoryEvalEngine::open_with_embedder(
            dir.path().to_path_buf(),
            config.to_eval_config(),
            embedder.clone(),
        )
        .map_err(EvalError::Setup)?;

        let specs: Vec<EvalRecordSpec> = user
            .preferences
            .iter()
            .map(|p| EvalRecordSpec {
                id: None,
                scope: "owner".to_owned(),
                kind: "preference".to_owned(),
                topic: Some(p.req_id.clone()),
                content: format!(
                    "领域：{}｜需求：{}｜正向偏好：{}｜负向禁忌：{}",
                    p.domain, p.requirement, p.pos, p.neg
                ),
                status: "active".to_owned(),
                sensitive: false,
                occurred_at: None,
                valid_from: None,
                valid_until: None,
                evidence_session_id: Some(user.user_id.clone()),
                evidence_message_id: Some(p.req_id.clone()),
            })
            .collect();
        total_prefs += specs.len();

        engine
            .ingest_records(specs)
            .await
            .map_err(EvalError::Other)?;

        let scopes = vec!["owner".to_owned()];
        for sit in &user.situations {
            if sit.requirement_ids.is_empty() || sit.situation.trim().is_empty() {
                continue;
            }
            let gold: HashSet<&str> = sit.requirement_ids.iter().map(String::as_str).collect();
            let res = engine
                .recall(
                    &scopes,
                    &sit.situation,
                    8,
                    config.apply_gate,
                    false,
                    None,
                    None,
                )
                .await
                .map_err(EvalError::Other)?;

            let first_rank = res
                .hits
                .iter()
                .position(|h| {
                    h.evidence
                        .iter()
                        .any(|(_, mid)| gold.contains(mid.as_str()))
                })
                .map(|i| i + 1);
            let primary_domain = sit
                .requirement_ids
                .first()
                .and_then(|r| r.split('-').next())
                .unwrap_or("general");
            acc.record_ranking(primary_domain, first_rank, res.total_chars);
        }

        engine.shutdown().await;
    }

    let notes = vec![format!(
        "Evaluated {} users ({total_prefs} Chinese preference records) matching real-life situations to gold requirement preferences.",
        users.len()
    )];
    Ok(vec![acc.finish(
        "pal-bench",
        split_name,
        source_mode,
        started.elapsed().as_millis() as u64,
        notes,
    )])
}

fn load_pal_bench_dataset(root: &Path) -> Result<Vec<PalUserData>, EvalError> {
    let pref_path = resolve_suite_path(
        root,
        &[
            "pal-bench/preference.json",
            "pal-bench/preference/preference.json",
            "preference/preference.json",
            "preference.json",
        ],
    )
    .ok_or_else(|| {
        EvalError::CaseLoad(format!(
            "PAL-Bench preference.json not found under {}",
            root.display()
        ))
    })?;
    let sit_path = resolve_suite_path(
        root,
        &[
            "pal-bench/situation.json",
            "pal-bench/situation/situation.json",
            "situation/situation.json",
            "situation.json",
        ],
    )
    .ok_or_else(|| {
        EvalError::CaseLoad(format!(
            "PAL-Bench situation.json not found under {}",
            root.display()
        ))
    })?;

    let pref_root: serde_json::Map<String, Value> =
        serde_json::from_str(&std::fs::read_to_string(&pref_path)?)
            .map_err(|e| EvalError::CaseLoad(format!("parse {}: {e}", pref_path.display())))?;
    let sit_root: serde_json::Map<String, Value> =
        serde_json::from_str(&std::fs::read_to_string(&sit_path)?)
            .map_err(|e| EvalError::CaseLoad(format!("parse {}: {e}", sit_path.display())))?;

    let mut user_ids: Vec<String> = pref_root.keys().cloned().collect();
    user_ids.sort();

    let mut users = Vec::new();
    for uid in user_ids {
        let mut preferences = Vec::new();
        if let Some(domains) = pref_root.get(&uid).and_then(Value::as_object) {
            for (domain, req_map) in domains {
                let Some(reqs) = req_map.as_object() else {
                    continue;
                };
                for (req_id, entry) in reqs {
                    let requirement = entry
                        .get("requirement")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let pref_obj = entry.get("preference");
                    let pos = pref_obj
                        .and_then(|p| p.get("pos"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let neg = pref_obj
                        .and_then(|p| p.get("neg"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    preferences.push(PalPreferenceEntry {
                        domain: domain.clone(),
                        req_id: req_id.clone(),
                        requirement,
                        pos,
                        neg,
                    });
                }
            }
        }

        let mut situations = Vec::new();
        if let Some(dates) = sit_root.get(&uid).and_then(Value::as_object) {
            for entry in dates.values() {
                let situation = entry
                    .get("situation")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let requirement_ids = entry
                    .get("requirement_ids")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                situations.push(PalSituationEntry {
                    requirement_ids,
                    situation,
                });
            }
        }

        users.push(PalUserData {
            user_id: uid,
            preferences,
            situations,
        });
    }
    Ok(users)
}
