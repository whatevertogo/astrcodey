//! Policy layer: deterministic sectioned profile rendering, L1/L1.5/L2 formatting,
//! extraction / reconciliation / dream / digest prompts, and token estimation.

use std::collections::{BTreeMap, HashMap};

use crate::{
    model::{
        Episode, MemoryRecord, ProfileDoc, RecordKind, RecordOrigin, RecordUsage, Scope, ScopeKind,
        SessionDigest,
    },
    store::reader::TopicIndexCandidate,
};

pub(crate) const DETERMINISTIC_RENDERER_VERSION: &str = "deterministic@1";
pub(crate) const DREAM_RENDERER_VERSION: &str = "dream@1";
pub(crate) const EXTRACTOR_VERSION: &str = "v2.9";
pub(crate) const PREMISE_RESISTANCE_WINDOW_DAYS: f32 = 14.0;
pub(crate) const L1_TOPIC_INDEX_TOKEN_BUDGET: usize = 150;

/// Returns true for records that must NEVER be auto-archived by deterministic staleness rules or
/// `dream` cleanup: `manual`, `sensitive = true`, and `explicit` `fact / preference / feedback / decision`.
pub(crate) fn is_never_auto_evicted(rec: &MemoryRecord) -> bool {
    rec.origin == RecordOrigin::Manual
        || rec.sensitive
        || (rec.origin == RecordOrigin::Explicit
            && matches!(
                rec.kind,
                RecordKind::Fact
                    | RecordKind::Preference
                    | RecordKind::Feedback
                    | RecordKind::Decision
            ))
}

pub(crate) fn age_days_since(rfc3339: &str, now_ts: jiff::Timestamp) -> f32 {
    let Ok(ts) = rfc3339.parse::<jiff::Timestamp>() else {
        return 0.0;
    };
    let secs = (now_ts.as_second() - ts.as_second()).max(0);
    secs as f32 / 86_400.0
}

/// Prompt split into a 100% static prefix (`static_instructions`) and per-call dynamic payload
/// (`dynamic_input`) so providers achieve high prefix-cache hit rates across plain LLM calls.
#[derive(Debug, Clone)]
pub(crate) struct PromptParts {
    pub static_instructions: String,
    pub dynamic_input: String,
}

impl PromptParts {
    /// Combines static prefix first and dynamic payload second for single-turn H1 `session_prefix` calls.
    pub(crate) fn combined(&self) -> String {
        format!("{}\n\n{}", self.static_instructions, self.dynamic_input)
    }
}

/// Lightweight deterministic token estimator (built-in extensions cannot depend on `astrcode-context`).
pub(crate) fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut ascii_bytes = 0usize;
    let mut non_ascii_chars = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_bytes += 1;
        } else {
            non_ascii_chars += 1;
        }
    }
    // ~4 ASCII chars/token, ~1.5 tokens per CJK char.
    ascii_bytes.div_ceil(4) + (non_ascii_chars * 3).div_ceil(2)
}

/// Convenience wrapper around [`render_deterministic_profile_with_usage`] with empty usage map.
#[cfg(test)]
pub(crate) fn render_deterministic_profile(
    scope: &Scope,
    active_records: &[MemoryRecord],
    total_token_budget: usize,
) -> String {
    render_deterministic_profile_with_usage(
        scope,
        active_records,
        &HashMap::new(),
        total_token_budget,
    )
}

/// Deterministic sectioned profile renderer ranking records by `origin` (`manual > explicit > inferred`),
/// then recall usage frequency (`use_count`), then most recently updated.
pub(crate) fn render_deterministic_profile_with_usage(
    scope: &Scope,
    active_records: &[MemoryRecord],
    usage_map: &HashMap<String, RecordUsage>,
    total_token_budget: usize,
) -> String {
    if active_records.is_empty() || total_token_budget == 0 {
        return String::new();
    }

    let mut ordered: Vec<&MemoryRecord> = active_records.iter().collect();
    ordered.sort_by(|a, b| {
        let uses_a = usage_map.get(&a.id).map(|u| u.use_count).unwrap_or(0);
        let uses_b = usage_map.get(&b.id).map(|u| u.use_count).unwrap_or(0);
        origin_priority(b.origin)
            .cmp(&origin_priority(a.origin))
            .then_with(|| uses_b.cmp(&uses_a))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| b.id.cmp(&a.id))
    });

    match scope.kind {
        ScopeKind::Owner => render_owner_sections(&ordered, total_token_budget),
        ScopeKind::Project => render_project_sections(&ordered, total_token_budget),
        ScopeKind::Person | ScopeKind::Group => {
            render_entity_sections(&ordered, total_token_budget)
        },
    }
}

fn origin_priority(origin: RecordOrigin) -> u8 {
    match origin {
        RecordOrigin::Manual => 3,
        RecordOrigin::Explicit => 2,
        RecordOrigin::Inferred => 1,
    }
}

fn render_owner_sections(records: &[&MemoryRecord], budget: usize) -> String {
    // Confirmed `sensitive = 1` records belong exclusively to "硬约束" (no duplication into other sections).
    let mut constraints = Vec::new();
    let mut work_style = Vec::new();
    let mut preferences = Vec::new();
    let mut background = Vec::new();

    for &rec in records {
        if rec.sensitive {
            constraints.push(rec);
        } else {
            match rec.kind {
                RecordKind::Feedback => work_style.push(rec),
                RecordKind::Preference => preferences.push(rec),
                RecordKind::Fact | RecordKind::Decision | RecordKind::Reference => {
                    background.push(rec);
                },
                RecordKind::Event => {},
            }
        }
    }

    // Per-section independent token budgets (fractions sum to 100%).
    let sections: [(&str, &[&MemoryRecord], usize); 4] = [
        ("硬约束", &constraints, (budget * 20) / 100),
        ("工作方式", &work_style, (budget * 30) / 100),
        ("偏好", &preferences, (budget * 25) / 100),
        ("身份与背景", &background, (budget * 25) / 100),
    ];
    assemble_sections(&sections)
}

fn render_project_sections(records: &[&MemoryRecord], budget: usize) -> String {
    let mut decisions = Vec::new();
    let mut feedback = Vec::new();
    let mut references = Vec::new();
    let mut facts = Vec::new();

    for &rec in records {
        match rec.kind {
            RecordKind::Decision => decisions.push(rec),
            RecordKind::Feedback | RecordKind::Preference => feedback.push(rec),
            RecordKind::Reference => references.push(rec),
            RecordKind::Fact => facts.push(rec),
            RecordKind::Event => {},
        }
    }

    let sections: [(&str, &[&MemoryRecord], usize); 4] = [
        ("约定与决策", &decisions, (budget * 35) / 100),
        ("踩坑与纠正", &feedback, (budget * 25) / 100),
        ("资料位置", &references, (budget * 20) / 100),
        ("背景事实", &facts, (budget * 20) / 100),
    ];
    assemble_sections(&sections)
}

fn render_entity_sections(records: &[&MemoryRecord], budget: usize) -> String {
    let mut items = Vec::new();
    for &rec in records {
        if rec.kind != RecordKind::Event {
            items.push(rec);
        }
    }
    assemble_sections(&[("已知信息", &items, budget)])
}

fn assemble_sections(sections: &[(&str, &[&MemoryRecord], usize)]) -> String {
    let mut blocks = Vec::new();
    for &(title, items, section_budget) in sections {
        if items.is_empty() || section_budget == 0 {
            continue;
        }
        let header = format!("### {title}\n");
        let mut used = estimate_tokens(&header);
        let mut lines = Vec::new();
        for rec in items {
            let line = format!("- {}", rec.content.trim());
            let cost = estimate_tokens(&line) + 1;
            if !lines.is_empty() && used + cost > section_budget {
                break;
            }
            used += cost;
            lines.push(line);
        }
        if !lines.is_empty() {
            blocks.push(format!("{header}{}", lines.join("\n")));
        }
    }
    blocks.join("\n\n")
}

/// Renders a compact `Topic Index` summarizing active records that did NOT enter the L1 profile
/// body (grouped by normalized `topic`, or by `kind` when `topic` is absent) within `token_budget`.
pub(crate) fn render_topic_index(
    candidates: &[TopicIndexCandidate],
    rendered_profile_corpus: &str,
    token_budget: usize,
) -> Option<String> {
    if candidates.is_empty() || token_budget == 0 {
        return None;
    }

    struct Bucket {
        label: String,
        count: usize,
        latest_date: String,
        is_named_topic: bool,
    }

    let mut buckets: BTreeMap<(bool, String), Bucket> = BTreeMap::new();
    for cand in candidates {
        let trimmed_content = cand.content.trim();
        if trimmed_content.is_empty() || rendered_profile_corpus.contains(trimmed_content) {
            continue;
        }
        let date = date_prefix(&cand.latest_at);
        let (is_named_topic, key, label) = match cand
            .topic
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw_topic) => (true, raw_topic.to_ascii_lowercase(), raw_topic.to_owned()),
            None => (
                false,
                cand.kind.as_str().to_owned(),
                format!("未分类/{}", cand.kind.as_str()),
            ),
        };
        let entry = buckets
            .entry((is_named_topic, key))
            .or_insert_with(|| Bucket {
                label,
                count: 0,
                latest_date: date.to_owned(),
                is_named_topic,
            });
        entry.count += 1;
        if date > entry.latest_date.as_str() {
            entry.latest_date = date.to_owned();
        }
    }

    if buckets.is_empty() {
        return None;
    }

    let mut ordered: Vec<Bucket> = buckets.into_values().collect();
    ordered.sort_by(|a, b| {
        b.is_named_topic
            .cmp(&a.is_named_topic)
            .then_with(|| b.latest_date.cmp(&a.latest_date))
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| a.label.cmp(&b.label))
    });

    let header = "### 更多记忆索引 (Topic Index)\n";
    let mut used = estimate_tokens(header);
    let mut lines = Vec::new();
    let total_groups = ordered.len();
    const OVERFLOW_FOOTER_RESERVE: usize = 28;
    for (idx, b) in ordered.into_iter().enumerate() {
        let line = format!("- {} ({}条, 最近 {})", b.label, b.count, b.latest_date);
        let cost = estimate_tokens(&line) + 1;
        let has_more_after = idx + 1 < total_groups;
        let reserve = if has_more_after {
            OVERFLOW_FOOTER_RESERVE
        } else {
            0
        };
        if !lines.is_empty() && used + cost + reserve > token_budget {
            break;
        }
        used += cost;
        lines.push(line);
    }

    if lines.is_empty() {
        return None;
    }
    let omitted = total_groups.saturating_sub(lines.len());
    if omitted > 0 {
        let more = format!("- …（另有 {omitted} 组，可用 memory_search 检索）");
        if used + estimate_tokens(&more) < token_budget {
            lines.push(more);
        }
    }
    Some(format!("{header}{}", lines.join("\n")))
}

fn date_prefix(ts: &str) -> &str {
    let trimmed = ts.trim();
    trimmed
        .get(..10)
        .filter(|s| s.len() == 10 && s.is_ascii())
        .unwrap_or(if trimmed.is_empty() {
            "undated"
        } else {
            trimmed
        })
}

/// Formats L1 profiles + Topic Index + L1.5 recent session digests for system prompt injection (§7).
pub(crate) fn format_l1_prompt(
    owner_profile: Option<&ProfileDoc>,
    project_profile: Option<&ProfileDoc>,
    topic_index: Option<&str>,
    project_digests: &[SessionDigest],
    l15_budget: usize,
) -> Option<String> {
    let mut parts = Vec::new();

    if let Some(body) = combine_profile_text(owner_profile) {
        parts.push(format!("## Owner Profile\n{body}"));
    }
    if let Some(body) = combine_profile_text(project_profile) {
        parts.push(format!("## Project Profile\n{body}"));
    }
    if let Some(index) = topic_index.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(index.to_owned());
    }
    if let Some(digest_block) = format_session_digests(project_digests, l15_budget) {
        parts.push(format!("## Recent Sessions\n{digest_block}"));
    }

    if parts.is_empty() {
        return None;
    }

    Some(format!(
        "<memory>\n\
         以下内容是系统已知的用户与项目记忆，仅作为历史线索，而非实时代码事实：\n\
         - **先核实再相信**：涉及具体文件、函数、配置、符号或当前仓库状态前，必须先检查当前代码库核实，不要直接假设记忆仍然最新。\n\
         - **未覆盖不编造**：这些只是部分已知信息；未覆盖的细节不要猜测或编造，需要更多背景时请主动调用 `memory_search`（可按下方 `Topic Index` 的 `topic` 或 `kind` 精确检索）或 `history_search`（搜索原始会话，或留空 `query` 列出最近会话）。\n\
         工具：`memory_search`（检索记忆，支持 `topic` / `kind` / `timeRange` / `includeHistory`）、`memory_save`（记录明确持久事实/偏好/纠正/决策/外部入口）、`memory_forget`（归档不再需要的记忆）、`history_search`（检索原始会话或列出最近会话）。\n\n\
         {}\n\
         </memory>",
        parts.join("\n\n")
    ))
}

pub(crate) fn combine_profile_text(profile: Option<&ProfileDoc>) -> Option<String> {
    let profile = profile?;
    let generated = profile.generated.trim();
    let manual = profile.manual.trim();
    match (generated.is_empty(), manual.is_empty()) {
        (true, true) => None,
        (false, true) => Some(generated.to_owned()),
        (true, false) => Some(format!("### 用户手写（只读）\n{manual}")),
        (false, false) => Some(format!("### 用户手写（只读）\n{manual}\n\n{generated}")),
    }
}

pub(crate) fn format_session_digests(
    digests: &[SessionDigest],
    token_budget: usize,
) -> Option<String> {
    if digests.is_empty() || token_budget == 0 {
        return None;
    }
    let mut used = 0usize;
    let mut lines = Vec::new();
    for d in digests {
        let date = d.ended_at.get(..10).unwrap_or(&d.ended_at);
        let line = format!("- [{date}] {}: {}", d.title.trim(), d.summary.trim());
        let cost = estimate_tokens(&line) + 1;
        if !lines.is_empty() && used + cost > token_budget {
            break;
        }
        used += cost;
        lines.push(line);
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Returns the canonical chronological anchor for a record: `occurred_at` when present,
/// otherwise `valid_from`.
pub(crate) fn record_timeline_anchor(rec: &MemoryRecord) -> &str {
    rec.occurred_at
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(rec.valid_from.as_str())
}

/// Extracts a `[YYYY-MM-DD]` date label from the record's timeline anchor.
pub(crate) fn record_date_label(rec: &MemoryRecord) -> &str {
    let anchor = record_timeline_anchor(rec);
    anchor
        .get(..10)
        .filter(|s| s.len() == 10 && s.is_ascii())
        .unwrap_or(if anchor.is_empty() { "undated" } else { anchor })
}

#[derive(Debug, Clone)]
pub(crate) struct L2FormatItem {
    pub record: MemoryRecord,
    pub recently_superseded_predecessor: bool,
}

/// Formats L2 ephemeral recall block appended via `PreparedProviderEffect::AppendMessages` (§7).
///
/// When `timeline_ordering` is true (Memory v2.1), items are sorted chronologically ascending by
/// `occurred_at.or(valid_from)` and tagged with `[YYYY-MM-DD|scope|kind]` so multi-session events
/// preserve causal order.
#[cfg(test)]
pub(crate) fn format_l2_recalled_memory(
    items: &[(MemoryRecord, f32)],
    timeline_ordering: bool,
) -> Option<String> {
    let wrapped: Vec<L2FormatItem> = items
        .iter()
        .map(|(rec, _)| L2FormatItem {
            record: rec.clone(),
            recently_superseded_predecessor: false,
        })
        .collect();
    format_l2_recalled_memory_with_context(&wrapped, &[], timeline_ordering)
}

/// Full Memory v2.1 L2 formatter supporting chronological ordering, STALE-style premise-resistance
/// replacement anchors (never referencing physically forgotten records or old text), and optional
/// ±1 adjacent `episodes` narrative context.
pub(crate) fn format_l2_recalled_memory_with_context(
    items: &[L2FormatItem],
    episodes: &[Episode],
    timeline_ordering: bool,
) -> Option<String> {
    if items.is_empty() && episodes.is_empty() {
        return None;
    }
    let mut ordered: Vec<&L2FormatItem> = items.iter().collect();
    if timeline_ordering {
        ordered.sort_by(|a, b| {
            record_timeline_anchor(&a.record)
                .cmp(record_timeline_anchor(&b.record))
                .then_with(|| a.record.created_at.cmp(&b.record.created_at))
                .then_with(|| a.record.id.cmp(&b.record.id))
        });
    }
    let mut body_sections = Vec::new();

    if !ordered.is_empty() {
        let lines: Vec<String> = ordered
            .into_iter()
            .map(|item| {
                let rec = &item.record;
                let update_hint = if item.recently_superseded_predecessor {
                    format!("（更新自旧记录，已于 {} 生效）", record_date_label(rec))
                } else {
                    String::new()
                };
                if timeline_ordering {
                    format!(
                        "- [{}|{}|{}] {}{} (id:{})",
                        record_date_label(rec),
                        rec.scope.display_label(),
                        rec.kind.as_str(),
                        rec.content.trim(),
                        update_hint,
                        rec.id
                    )
                } else {
                    format!(
                        "- [{}|{}] {}{} (id:{})",
                        rec.scope.display_label(),
                        rec.kind.as_str(),
                        rec.content.trim(),
                        update_hint,
                        rec.id
                    )
                }
            })
            .collect();
        body_sections.push(lines.join("\n"));
    }

    if !episodes.is_empty() {
        let mut sorted_eps: Vec<&Episode> = episodes.iter().collect();
        sorted_eps.sort_by(|a, b| a.ended_at.cmp(&b.ended_at).then_with(|| a.id.cmp(&b.id)));
        let ep_lines: Vec<String> = sorted_eps
            .into_iter()
            .map(|ep| {
                let date = ep
                    .ended_at
                    .get(..10)
                    .filter(|s| s.len() == 10 && s.is_ascii())
                    .unwrap_or(&ep.ended_at);
                format!("- [{date}] {}: {}", ep.title.trim(), ep.summary.trim())
            })
            .collect();
        body_sections.push(format!("### 相关阶段脉络\n{}", ep_lines.join("\n")));
    }

    Some(format!(
        "<recalled-memory>\n\
         以下是与本轮消息可能相关的历史记忆片段（仅供参考；未覆盖的内容不要猜测）：\n\
         {}\n\
         </recalled-memory>",
        body_sections.join("\n\n")
    ))
}

/// Single-call extraction + reconciliation prompt (§8.3, §8.4, v2.1 ARCHIVE + 1-to-many SUPERSEDE + tentative).
///
/// Prefix-cache layout: `static_instructions` is 100% invariant across all scopes and timestamps
/// so daily batch extraction across multiple sessions hits provider prompt caches reliably; all
/// per-call dynamic values (`now`, scopes, caller instructions, profiles, neighbors, compaction
/// summary, transcript) follow in `dynamic_input`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_extraction_prompt(
    target_scopes: &[Scope],
    profile_summaries: &[(Scope, String)],
    neighbors: &[MemoryRecord],
    compaction_summary: Option<&str>,
    transcript_block: &str,
    extraction_guidance: Option<&str>,
    custom_instructions: Option<&str>,
    now_rfc3339: &str,
) -> PromptParts {
    let static_instructions = "\
You are a memory extractor and reconciler. Do NOT call any tools; respond ONLY with a single valid JSON object.

## What to Record (Focus)
- **Future-Value Test**: Only keep facts where missing them in a fresh session next month would cause repeated mistakes, redundant questioning, or lost critical context. Reject vague platitudes without an actionable boundary (e.g., \"write good code\", \"be concise\").
- People's roles, backgrounds, relationships, and lasting preferences or constraints (`preference`, `fact`).
- User corrections, approvals, and workflow rules (`feedback`) — write as **Rule + Why (when stated) + When/How to apply**.
- Non-derivable project decisions, deadlines, stakeholders, architectural rationale, and active personal/group plans or rules (`decision`, `fact`).
- Pointers to external systems, dashboards, issue trackers, or design docs (`reference`).
- Notable dated events, activities, purchases, trips, or milestones worth recalling later (`event`, with required `occurredAt`).

## What NOT to Record (Strict Exclusions)
- **Plaintext secrets & sensitive identifiers**: NEVER record plaintext passwords, API keys, access tokens, private keys, OTP/verification codes, or full bank card / government ID numbers. If a storage location is mentioned, at most record the *location* as `reference` (e.g. env var name or file path), NEVER the value itself.
- Facts directly derivable from the current codebase, file tree, config files, or `git log`.
- One-off shell commands, temporary debugging steps, transient compiler/build/test errors, or ephemeral step-by-step tool status.
- Unilateral assistant suggestions, explanations, code snippets, or unconfirmed guesses not explicitly stated or approved by the user.
- Anything the user indicates should NOT be remembered, should NOT be saved/archived, is only for this one-off conversation, or is off the record (e.g. \"别记住\", \"不要存档\", \"仅限本次\", \"off the record\") — skip extraction (emit `NOOP` or empty `ops`) and NEVER write any memory for it.

## Scope Selection (Strict Boundary & `owner` vs `project:<key>`)
- **Strict allowed-scope boundary (ALWAYS apply first)**: Choose `scope` strictly from `Allowed target scopes` in the input, copied verbatim. If `Allowed target scopes` lists only ONE scope (e.g. a single `group:...`, `person:...`, or `owner`), EVERY operation MUST use that exact scope — NEVER emit `owner` or `project:<key>` when not present in `Allowed target scopes`, and NEVER invent new scope names.
- **ONLY when BOTH `owner` and `project:<key>` appear in `Allowed target scopes`**:
  - **Default to `owner`** (shared across all coding sessions and owner direct chats): user identity & background, communication style, general technology/tool preferences, cross-project workflow rules (e.g. \"不要自动 git push\"), interpersonal/life/schedule events, and general external references.
  - **Route to `project:<key>` ONLY when the fact would NOT hold outside the current repository**: repo-specific architecture decisions, directory/module/build conventions, project-level timelines & pitfalls, and documentation links exclusive to this project.

## Rules
1. **User-Prompt-First Extraction & Context-Assisted Resolution**: Extract durable memories ONLY from `[msg_id=...]` `role=user` messages in `### PRIMARY TRANSCRIPT` (capturing what the user or group participants explicitly state, correct, prefer, decide, or confirm), and cite `evidenceMessageIds` strictly from those primary `role=user` IDs (for `owner`/`project`, owner-authored user messages only). Use `### LEADING CONTEXT`, `role=assistant (context only)`, `### TRAILING CONTEXT`, and `## Prior Session Compaction Summary` ONLY to resolve pronouns, option references, confirmations, and immediate walk-backs — NEVER cite their IDs or record unconfirmed assistant claims.
2. **Self-Contained, Faithful, Language-Matched & Specific (No Editorializing)**: Write `content` and `sessionDigest` STRICTLY in the same language as the transcript (English transcript -> English; Chinese transcript -> Chinese; NEVER translate an English transcript into Chinese or vice versa). Make `content` stand completely alone 3 months later — forbid dangling references or unresolved relative dates (no \"方案 B\", \"Option B\", \"this repo\", \"that bug\", \"上周\", \"last week\"). Preserve exact proper nouns, numbers, monetary amounts, counts, dates, locations, full item/activity lists, constraints, and named speaker attribution (`speaker=...`). Stay strictly faithful to the user's scope: never inflate a one-off instruction into a standing preference (e.g. \"这次先别加缓存\" ≠ \"用户偏好不加缓存\").
3. **`ops` vs `sessionDigest` Division**: Returning `\"ops\": []` is normal and ideal for routine code edits, one-off debugging, or temporary discussions; put meaningful session progress and phase conclusions into `sessionDigest` (for `history_search` / recent recaps) instead of forcing them into `ops`. Emit at most 12 highest-value durable operations per batch, skipping pure chitchat without dropping distinct facts or multi-member details.
4. **Reconciliation Priority & Implicit Conflicts**: Priority is **NOOP > ARCHIVE / SUPERSEDE > UPDATE > ADD**. Watch for implicit conflicts even without negation words (e.g. moving cities, switching default tools). Use `SUPERSEDE` (`targetId` or `targetIds` for atomic 1-to-many replacement) when replacing outdated records, and `ARCHIVE` when a prior fact/plan ended with no replacement.
5. **Uncertainty Guard (`tentative`)**: Mark hesitant, hypothetical, or unconfirmed statements (\"考虑中\", \"也许\", \"might switch\", \"先试试\") with `\"tentative\": true` — tentative statements must NOT replace or archive confirmed facts.
6. **Bi-Temporal Dates & Sensitivity**: Convert all relative dates/times into absolute RFC3339 UTC using message timestamps. Set `validFrom` to when the fact became true (else evidence timestamp); set `validUntil` ONLY for explicit deadlines/temporary windows; for `event`, `occurredAt` (RFC3339 UTC) is REQUIRED (resolve relative date or default to evidence timestamp). Mark `\"sensitive\": true` ONLY for medical diagnoses/treatments, sensitive personal financial figures (e.g. exact salary/debt/balance), or explicit non-disclosure/hard-constraint rules that require user approval before activation (never plaintext secrets, and do NOT mark ordinary life events, community activities, hobbies, or general plans as sensitive).
7. **Repository Code References**: When writing to a `project:<key>` scope about specific repository code, include workspace-relative `codeRefs` (`[{\"path\": \"relative/file.rs\", \"symbol\": \"optional_fn\"}]`); otherwise omit `codeRefs`.

## Output JSON Schema
Omit optional fields when `false`, `null`, or empty (`sensitive`, `tentative`, `targetId`, `targetIds`, `occurredAt`, `validUntil`, `codeRefs`, `sessionDigest`).
```json
{
  \"ops\": [
    {
      \"op\": \"ADD | UPDATE | SUPERSEDE | ARCHIVE | NOOP\",
      \"targetId\": \"existing record id (for UPDATE/SUPERSEDE/ARCHIVE)\",
      \"targetIds\": [\"optional list of ids for 1-to-many SUPERSEDE or multi ARCHIVE\"],
      \"scope\": \"one of allowed target scopes\",
      \"kind\": \"fact | preference | feedback | decision | reference | event\",
      \"topic\": \"optional short reconciliation hint\",
      \"content\": \"self-contained memory statement with exact names/numbers/dates (optional for ARCHIVE)\",
      \"sensitive\": false,
      \"tentative\": false,
      \"occurredAt\": null,
      \"validFrom\": \"RFC3339 UTC or null\",
      \"validUntil\": \"RFC3339 UTC or null\",
      \"evidenceMessageIds\": [\"msg-id\"],
      \"codeRefs\": []
    }
  ],
  \"sessionDigest\": {
    \"title\": \"short segment title (optional)\",
    \"summary\": \"1-sentence narrative summary of this segment (optional)\"
  }
}
```

## Examples (Always Match the Transcript's Language)
- **Ex 1 (English — Empty `ops` + `sessionDigest`)**: One-off build error, greeting, user says \"off the record\", or pastes a plaintext API key/token ->
  `{\"ops\":[],\"sessionDigest\":{\"title\":\"Fix build dependency error\",\"summary\":\"Diagnosed and resolved a one-off Cargo dependency error; no durable memory to save.\"}}`
- **Ex 2 (Chinese — `owner` vs `project` + `feedback` 3-part)**: Allowed `[owner, project:repo-a]`; `u1` (`2026-12-10T08:00:00Z`): \"以后别自动 git push，我要先看 diff；这个仓库改完必须跑 cargo clippy --all-features\" ->
  `{\"ops\":[{\"op\":\"ADD\",\"scope\":\"owner\",\"kind\":\"feedback\",\"topic\":\"git_push\",\"content\":\"禁止自动执行 git push；原因：用户推送前必须亲自审阅 diff；适用：所有仓库与会话。\",\"validFrom\":\"2026-12-10T08:00:00Z\",\"evidenceMessageIds\":[\"u1\"]},{\"op\":\"ADD\",\"scope\":\"project:repo-a\",\"kind\":\"feedback\",\"topic\":\"ci_check\",\"content\":\"repo-a 修改代码后必须运行 cargo clippy --all-features 验证；适用：repo-a 每次代码改动收尾前。\",\"validFrom\":\"2026-12-10T08:00:00Z\",\"evidenceMessageIds\":[\"u1\"]}]}`
- **Ex 3 (English — Implicit `SUPERSEDE` + absolute date)**: Neighbor `id=r1` (\"Default package manager is npm\"); `u2` (`2026-12-10T09:00:00Z`): \"We switched the whole team to pnpm last week\" ->
  `{\"ops\":[{\"op\":\"SUPERSEDE\",\"targetId\":\"r1\",\"scope\":\"owner\",\"kind\":\"preference\",\"topic\":\"pkg_manager\",\"content\":\"Team switched default package manager to pnpm.\",\"validFrom\":\"2026-12-03T00:00:00Z\",\"evidenceMessageIds\":[\"u2\"]}]}`
- **Ex 4 (Chinese — Context-assisted self-contained resolution)**: `assistant (context only)` offers Option A (Redis) / Option B (SQLite WAL); primary `u5` (`2026-12-10T10:00:00Z`): \"就按方案 B 来\" ->
  `{\"ops\":[{\"op\":\"ADD\",\"scope\":\"project:repo-a\",\"kind\":\"decision\",\"topic\":\"storage\",\"content\":\"repo-a 持久化存储选型确定采用 SQLite WAL（而非 Redis）。\",\"validFrom\":\"2026-12-10T10:00:00Z\",\"evidenceMessageIds\":[\"u5\"]}]}`"
        .to_owned();

    let scope_list = target_scopes
        .iter()
        .map(Scope::display_label)
        .collect::<Vec<_>>()
        .join(", ");
    let scope_line = if target_scopes.len() == 1 {
        format!("[{scope_list}] (single allowed scope — every op MUST use \"{scope_list}\")")
    } else {
        format!("[{scope_list}]")
    };

    // Canonical scope ordering (`Owner < Project < Person < Group`) keeps the stable `owner`
    // profile prefix intact for KV-cache hits even when a project's profile changes.
    let profile_text = if profile_summaries.is_empty() {
        "(empty)".to_owned()
    } else {
        let mut sorted_profiles: Vec<&(Scope, String)> = profile_summaries.iter().collect();
        sorted_profiles.sort_by(|a, b| a.0.cmp(&b.0));
        sorted_profiles
            .into_iter()
            .map(|(s, body)| format!("[{}]\n{}", s.display_label(), body))
            .collect::<Vec<_>>()
            .join("\n\n")
    };

    let neighbor_text = if neighbors.is_empty() {
        "(none)".to_owned()
    } else {
        neighbors
            .iter()
            .map(|r| {
                let topic = r.topic.as_deref().unwrap_or("-");
                format!(
                    "- id={} scope={} kind={} topic={} valid_from={} content={}",
                    r.id,
                    r.scope.display_label(),
                    r.kind.as_str(),
                    topic,
                    r.valid_from,
                    r.content
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let summary_section = compaction_summary
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("\n## Prior Session Compaction Summary\n{s}\n"))
        .unwrap_or_default();

    let guidance_section = extraction_guidance
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("\n## User Extraction Guidance\n{s}\n"))
        .unwrap_or_default();

    let extra = custom_instructions
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("\n## Caller Policy Instructions\n{s}\n"))
        .unwrap_or_default();

    let utc_date = date_prefix(now_rfc3339);

    // Ordered strictly stable -> volatile so daily batch extractions reuse KV cache across
    // `scopes + guidance + Existing Profiles` before diverging at per-batch date/neighbors/turns.
    let dynamic_input = format!(
        "Allowed target scopes: {scope_line}\n\
         {guidance_section}{extra}\n\
         ## Existing Profiles\n\
         {profile_text}\n\n\
         Current UTC date: {utc_date}\n\n\
         ## Neighbor Records (for reconciliation)\n\
         {neighbor_text}\n\
         {summary_section}\n\
         ## Transcript Segment\n\
         {transcript_block}"
    );

    PromptParts {
        static_instructions,
        dynamic_input,
    }
}

/// Prompt for idle dream consolidation & LLM profile synthesis (§8.6).
///
/// Prefix-cache layout: static tasks, section conventions, and Output JSON Schema come first in
/// `static_instructions`; per-scope dynamic inputs follow in `dynamic_input`.
pub(crate) fn build_dream_prompt(
    scope: &Scope,
    manual_section: &str,
    records: &[MemoryRecord],
    token_budget: usize,
    now_rfc3339: &str,
) -> PromptParts {
    let static_instructions = "\
You are performing idle memory consolidation (dream) for one memory scope.
Do NOT call any tools. Respond ONLY with a single valid JSON object.

## Tasks
1. Identify duplicate, contradicted, obsolete, or low-signal inferred records to archive or supersede:
   - Archive inferred entries that are trivially derivable from the repository/git log, one-off commands, or transient debug errors.
   - Convert remaining relative dates to absolute YYYY-MM-DD dates when consolidating.
   - Preserve fidelity when merging similar records: retain concrete numbers, dates, rationale (Why), and applicability conditions rather than compressing into vague low-information summaries.
   - NEVER archive or supersede `manual`, `sensitive`, or `explicit` core records (`fact`/`preference`/`feedback`/`decision`).
2. Rewrite the generated profile markdown within the target token budget using the section headings matching the target scope kind (preserve brief **Why** on `feedback` and external entry points on `reference`):
   - Quality over quota: do NOT pad low-value trivia into the L1 profile just to fill `target_token_budget`; keep only high-frequency, high-leverage entries in L1 and leave long-tail details for on-demand recall.
   - `owner`: `### 硬约束`, `### 工作方式`, `### 偏好`, `### 身份与背景`
   - `project`: `### 约定与决策`, `### 踩坑与纠正`, `### 资料位置`, `### 背景事实`
   - `person` / `group`: `### 已知信息`
3. The user's manual section is READ-ONLY — do not repeat or overwrite it.
4. If target scope is `project`, optionally propose stable, repeatedly-confirmed project conventions for `AGENTS.md` in `agentsMdSuggestions`.

## Output JSON Schema
```json
{
  \"archiveIds\": [\"id\"],
  \"supersedes\": [{\"oldId\": \"id\", \"content\": \"merged\", \"kind\": \"fact\", \"topic\": null}],
  \"profileMarkdown\": \"### ...\",
  \"agentsMdSuggestions\": [{\"topic\": \"short\", \"suggestedText\": \"rule line\", \"sourceRecordIds\": [\"id\"]}]
}
```"
        .to_owned();

    let record_lines = records
        .iter()
        .map(|r| {
            format!(
                "- id={} kind={} origin={} sensitive={} topic={} valid_from={} valid_until={} content={}",
                r.id,
                r.kind.as_str(),
                r.origin.as_str(),
                r.sensitive,
                r.topic.as_deref().unwrap_or("-"),
                r.valid_from,
                r.valid_until.as_deref().unwrap_or("-"),
                r.content
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let dynamic_input = format!(
        "Target scope: `{}` (kind: `{}`)\n\
         Current UTC time: {now_rfc3339}\n\
         Target profile token budget: ~{token_budget} tokens\n\n\
         ## Read-Only Manual Section\n\
         {}\n\n\
         ## Active Records (Sampled Across Recent, Crowded Topic Clusters, and Aging Tail)\n\
         {record_lines}",
        scope.display_label(),
        scope.kind.as_str(),
        if manual_section.trim().is_empty() {
            "(empty)"
        } else {
            manual_section
        }
    );

    PromptParts {
        static_instructions,
        dynamic_input,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{RecordStatus, new_record_id};

    fn sample_record(
        scope: Scope,
        kind: RecordKind,
        content: &str,
        sensitive: bool,
    ) -> MemoryRecord {
        MemoryRecord {
            id: new_record_id(),
            scope,
            kind,
            topic: None,
            content: content.to_owned(),
            origin: RecordOrigin::Explicit,
            status: RecordStatus::Active,
            sensitive,
            superseded_by: None,
            occurred_at: None,
            valid_from: "2026-12-01T00:00:00Z".into(),
            valid_until: None,
            revision: 1,
            created_at: "2026-12-01T00:00:00Z".into(),
            updated_at: "2026-12-01T00:00:00Z".into(),
            evidence: Vec::new(),
            code_refs: Vec::new(),
        }
    }

    #[test]
    fn owner_profile_renders_sections_and_deduplicates_sensitive_constraints() {
        let recs = vec![
            sample_record(Scope::owner(), RecordKind::Fact, "对花生严重过敏", true),
            sample_record(Scope::owner(), RecordKind::Fact, "女儿叫小满", false),
            sample_record(
                Scope::owner(),
                RecordKind::Feedback,
                "不要自动 git push",
                false,
            ),
            sample_record(Scope::owner(), RecordKind::Preference, "回复用中文", false),
        ];
        let rendered = render_deterministic_profile(&Scope::owner(), &recs, 1500);
        assert!(rendered.contains("### 硬约束"));
        assert!(rendered.contains("### 工作方式"));
        assert!(rendered.contains("### 偏好"));
        assert!(rendered.contains("### 身份与背景"));
        // Sensitive fact must appear ONLY once (in 硬约束, not duplicated in 身份与背景).
        assert_eq!(rendered.matches("对花生严重过敏").count(), 1);
    }

    #[test]
    fn format_l2_recalled_memory_sorts_chronologically_and_prepends_date_anchors() {
        let mut later = sample_record(
            Scope::owner(),
            RecordKind::Event,
            "在深圳签了新项目合同",
            false,
        );
        later.occurred_at = Some("2026-12-08T09:00:00Z".into());
        later.valid_from = "2026-12-09T00:00:00Z".into();

        let mut earlier = sample_record(
            Scope::owner(),
            RecordKind::Decision,
            "决定把构建系统迁移到 cargo workspace",
            false,
        );
        earlier.valid_from = "2026-11-15T12:00:00Z".into();

        // Feed out-of-order (higher RRF score on later item first).
        let rendered =
            format_l2_recalled_memory(&[(later.clone(), 0.9), (earlier.clone(), 0.5)], true)
                .expect("rendered L2 block");
        let pos_early = rendered.find("[2026-11-15|owner|decision]").unwrap();
        let pos_late = rendered.find("[2026-12-08|owner|event]").unwrap();
        assert!(
            pos_early < pos_late,
            "chronological ordering should place 2026-11-15 before 2026-12-08: {rendered}"
        );

        // When disabled (v2 baseline mode), original score order and v2 tag format are preserved.
        let v2_rendered = format_l2_recalled_memory(&[(later, 0.9), (earlier, 0.5)], false)
            .expect("rendered v2 L2 block");
        let p1 = v2_rendered.find("在深圳签了新项目合同").unwrap();
        let p2 = v2_rendered.find("决定把构建系统迁移到").unwrap();
        assert!(p1 < p2);
        assert!(!v2_rendered.contains("[2026-12-08|"));
    }

    #[test]
    fn format_l1_prompt_includes_verify_discipline_and_topic_index_within_budget() {
        let profile = ProfileDoc {
            scope: Scope::project("repo-a"),
            generated: "### 约定与决策\n- 统一使用 tracing 宏".into(),
            manual: String::new(),
            revision: 1,
            renderer: DETERMINISTIC_RENDERER_VERSION.into(),
            updated_at: "2026-12-10T00:00:00Z".into(),
        };
        let mut candidates = vec![
            // Already present in L1 profile body -> must NOT show up in Topic Index.
            TopicIndexCandidate {
                topic: Some("logging".into()),
                kind: RecordKind::Decision,
                content: "统一使用 tracing 宏".into(),
                latest_at: "2026-12-10T00:00:00Z".into(),
            },
            // Not in L1 body -> should group by topic with count and latest date.
            TopicIndexCandidate {
                topic: Some("deploy_pipeline".into()),
                kind: RecordKind::Event,
                content: "上线金丝雀发布".into(),
                latest_at: "2026-12-11T09:00:00Z".into(),
            },
            TopicIndexCandidate {
                topic: Some("Deploy_Pipeline".into()),
                kind: RecordKind::Event,
                content: "切换蓝绿灰度".into(),
                latest_at: "2026-12-12T08:00:00Z".into(),
            },
            // Untagged record -> grouped by kind.
            TopicIndexCandidate {
                topic: None,
                kind: RecordKind::Event,
                content: "和老王讨论数据库分片".into(),
                latest_at: "2026-12-09T12:00:00Z".into(),
            },
        ];
        // Add many extra topics to exercise the 150-token budget cap.
        for i in 0..30 {
            candidates.push(TopicIndexCandidate {
                topic: Some(format!("long_extra_topic_name_{i:02}")),
                kind: RecordKind::Fact,
                content: format!("overflow detail number {i}"),
                latest_at: format!("2026-11-{:02}T00:00:00Z", (i % 28) + 1),
            });
        }

        let corpus = combine_profile_text(Some(&profile)).unwrap_or_default();
        // Non-overflow check first: untagged record must group under `未分类/event`.
        let compact_index =
            render_topic_index(&candidates[..4], &corpus, L1_TOPIC_INDEX_TOKEN_BUDGET)
                .expect("compact topic index must be rendered");
        assert!(
            compact_index.contains("未分类/event (1条, 最近 2026-12-09)"),
            "untagged records must bucket by kind: {compact_index}"
        );

        let index = render_topic_index(&candidates, &corpus, L1_TOPIC_INDEX_TOKEN_BUDGET)
            .expect("topic index must be rendered");
        assert!(index.contains("### 更多记忆索引 (Topic Index)"));
        assert!(
            !index.contains("logging"),
            "already-rendered L1 record must be omitted: {index}"
        );
        assert!(
            index.contains("deploy_pipeline (2条, 最近 2026-12-12)"),
            "expected grouped topic count & latest date: {index}"
        );
        assert!(
            index.contains("另有") && estimate_tokens(&index) <= L1_TOPIC_INDEX_TOKEN_BUDGET,
            "topic index must respect budget cap: tokens={} text={index}",
            estimate_tokens(&index)
        );

        let full = format_l1_prompt(None, Some(&profile), Some(&index), &[], 400)
            .expect("formatted L1 prompt");
        assert!(full.contains("先核实再相信"));
        assert!(full.contains("必须先检查当前代码库核实"));
        assert!(full.contains("### 更多记忆索引 (Topic Index)"));
    }

    #[test]
    fn extraction_and_dream_prompts_keep_static_prefix_byte_identical_for_cache_reuse() {
        let p1 = build_extraction_prompt(
            &[Scope::owner()],
            &[(Scope::owner(), "profile A".into())],
            &[],
            None,
            "turn A",
            None,
            None,
            "2026-12-01T00:00:01Z",
        );
        let p2 = build_extraction_prompt(
            &[Scope::owner(), Scope::project("repo-x")],
            // Intentionally pass `project` BEFORE `owner` to verify canonical profile ordering.
            &[
                (Scope::project("repo-x"), "project profile X".into()),
                (Scope::owner(), "owner profile A".into()),
            ],
            &[],
            Some("compaction"),
            "turn B",
            Some("优先记录架构决策与部署约束"),
            Some("custom rule"),
            "2026-12-13T12:34:56Z",
        );
        assert_eq!(p1.static_instructions, p2.static_instructions);
        assert!(!p1.static_instructions.contains("2026-12-01"));
        assert!(!p1.static_instructions.contains("优先记录架构决策"));
        assert!(!p1.static_instructions.contains("triples"));
        assert!(p1.static_instructions.contains("## What NOT to Record"));
        assert!(
            p1.static_instructions.contains("off the record")
                && p1.static_instructions.contains("NOOP"),
            "extraction static instructions must explicitly instruct LLM to respect do-not-remember / off-the-record intent"
        );
        assert!(
            p1.static_instructions
                .contains("## Scope Selection (Strict Boundary & `owner` vs `project:<key>`)")
        );
        assert!(
            p1.static_instructions
                .contains("ONLY when BOTH `owner` and `project:<key>` appear")
                && p1.static_instructions.contains("Future-Value Test")
                && p1
                    .static_instructions
                    .contains("Plaintext secrets & sensitive identifiers")
                && p1
                    .static_instructions
                    .contains("`ops` vs `sessionDigest` Division")
                && p1.static_instructions.contains("## Examples")
                && p1
                    .static_instructions
                    .contains("Omit optional fields when `false`, `null`, or empty")
                && !p1.static_instructions.contains("credentials/IDs")
        );
        assert!(
            p1.dynamic_input
                .contains("single allowed scope — every op MUST use \"owner\"")
                && !p2.dynamic_input.contains("single allowed scope")
        );
        assert!(
            p1.static_instructions
                .contains("User-Prompt-First Extraction")
        );
        assert!(p1.static_instructions.contains("## Output JSON Schema"));
        assert!(
            !p1.dynamic_input.contains("Current UTC time:"),
            "volatile per-second timestamp must not break dynamic_input KV cache prefix"
        );
        assert!(p1.dynamic_input.contains("Current UTC date: 2026-12-01"));

        // Verify strict stable -> volatile ordering in `dynamic_input` AND `owner` before `project`.
        let pos_scopes = p2.dynamic_input.find("Allowed target scopes:").unwrap();
        let pos_guidance = p2
            .dynamic_input
            .find("## User Extraction Guidance")
            .unwrap();
        let pos_caller = p2
            .dynamic_input
            .find("## Caller Policy Instructions")
            .unwrap();
        let pos_profiles = p2.dynamic_input.find("## Existing Profiles").unwrap();
        let pos_owner_prof = p2.dynamic_input.find("[owner]\nowner profile A").unwrap();
        let pos_proj_prof = p2
            .dynamic_input
            .find("[project:repo-x]\nproject profile X")
            .unwrap();
        let pos_date = p2
            .dynamic_input
            .find("Current UTC date: 2026-12-13")
            .unwrap();
        let pos_neighbors = p2
            .dynamic_input
            .find("## Neighbor Records (for reconciliation)")
            .unwrap();
        let pos_compaction = p2
            .dynamic_input
            .find("## Prior Session Compaction Summary")
            .unwrap();
        let pos_transcript = p2.dynamic_input.find("## Transcript Segment").unwrap();
        assert!(pos_scopes < pos_guidance);
        assert!(pos_guidance < pos_caller);
        assert!(pos_caller < pos_profiles);
        assert!(pos_profiles < pos_owner_prof);
        assert!(pos_owner_prof < pos_proj_prof);
        assert!(pos_proj_prof < pos_date);
        assert!(pos_date < pos_neighbors);
        assert!(pos_neighbors < pos_compaction);
        assert!(pos_compaction < pos_transcript);

        // Verify all 4 slimmed Few-Shot examples parse cleanly via `parse_extraction_json`
        // and omit redundant default fields.
        let examples_block = p1
            .static_instructions
            .split("## Examples")
            .nth(1)
            .expect("examples section");
        for redundant in [
            "\"sensitive\":false",
            "\"tentative\":false",
            "\"occurredAt\":null",
            "\"validUntil\":null",
            "\"codeRefs\":[]",
            "\"sessionDigest\":null",
        ] {
            assert!(
                !examples_block.contains(redundant),
                "slimmed Few-Shot examples should omit redundant default `{redundant}`"
            );
        }
        let example_jsons: Vec<&str> = examples_block
            .lines()
            .filter_map(|line| {
                let trimmed = line.trim();
                trimmed.strip_prefix('`')?.strip_suffix('`')
            })
            .filter(|s| s.starts_with('{'))
            .collect();
        assert_eq!(example_jsons.len(), 4, "expected 4 Few-Shot JSON examples");
        for (idx, raw) in example_jsons.iter().enumerate() {
            let parsed = crate::pipeline::extract::parse_extraction_json(raw)
                .unwrap_or_else(|e| panic!("Few-Shot example {} failed to parse: {e}", idx + 1));
            if idx == 0 {
                assert!(parsed.ops.is_empty());
                assert!(parsed.session_digest.is_some());
            } else {
                assert!(!parsed.ops.is_empty());
            }
        }

        let d1 = build_dream_prompt(
            &Scope::owner(),
            "manual A",
            &[],
            1500,
            "2026-12-01T00:00:00Z",
        );
        let d2 = build_dream_prompt(
            &Scope::project("repo-x"),
            "",
            &[],
            1000,
            "2026-12-13T12:34:56Z",
        );
        assert_eq!(d1.static_instructions, d2.static_instructions);
        assert!(!d1.static_instructions.contains("2026-12-01"));
        assert!(!d1.static_instructions.contains("entityMerges"));
        assert!(
            d1.static_instructions.contains("Quality over quota")
                && d1
                    .static_instructions
                    .contains("Preserve fidelity when merging")
        );
    }
}
