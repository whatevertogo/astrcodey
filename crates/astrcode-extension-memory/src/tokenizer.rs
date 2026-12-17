//! Unified lexical tokenization, compact u32 CJK bigrams, entity boundary matching,
//! deterministic entity extraction, hard qualifiers, and temporal intent detection.

use std::collections::{BTreeSet, HashMap, HashSet};

// Sorted lexicographically for O(log n) `binary_search`; verified by unit test.
const EN_STOPWORDS: &[&str] = &[
    "a",
    "about",
    "advice",
    "an",
    "and",
    "are",
    "as",
    "at",
    "be",
    "been",
    "being",
    "but",
    "by",
    "can",
    "could",
    "did",
    "do",
    "does",
    "done",
    "for",
    "from",
    "get",
    "got",
    "had",
    "has",
    "have",
    "he",
    "help",
    "her",
    "here",
    "hers",
    "him",
    "his",
    "how",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "just",
    "know",
    "let",
    "like",
    "looking",
    "make",
    "may",
    "me",
    "might",
    "more",
    "most",
    "much",
    "must",
    "my",
    "need",
    "no",
    "not",
    "now",
    "of",
    "on",
    "one",
    "only",
    "or",
    "other",
    "our",
    "out",
    "over",
    "people",
    "please",
    "question",
    "really",
    "said",
    "same",
    "say",
    "see",
    "she",
    "should",
    "so",
    "some",
    "someone",
    "something",
    "still",
    "such",
    "take",
    "tell",
    "than",
    "that",
    "the",
    "their",
    "them",
    "then",
    "there",
    "these",
    "they",
    "thing",
    "things",
    "think",
    "this",
    "those",
    "through",
    "to",
    "too",
    "up",
    "us",
    "use",
    "very",
    "want",
    "was",
    "way",
    "we",
    "well",
    "were",
    "what",
    "when",
    "where",
    "which",
    "who",
    "why",
    "will",
    "with",
    "would",
    "yes",
    "yet",
    "you",
    "your",
];

// Sorted by Unicode scalar value for O(log n) `binary_search`; verified by unit test.
const ZH_STOP_CHARS: &[char] = &[
    '一', '上', '下', '不', '与', '且', '个', '中', '为', '么', '之', '也', '了', '于', '什', '他',
    '以', '们', '会', '但', '你', '做', '其', '到', '去', '可', '吗', '吧', '呀', '呢', '和', '哇',
    '哈', '哦', '啊', '嗯', '在', '地', '她', '如', '它', '对', '就', '帮', '很', '得', '怎', '想',
    '我', '或', '所', '把', '是', '有', '来', '果', '用', '的', '看', '着', '给', '而', '能', '被',
    '要', '让', '说', '请', '过', '这', '那', '都', '里', '问',
];

// Sorted lexicographically for O(log n) `binary_search`; verified by unit test.
const SHORT_TECH_ALLOWLIST: &[&str] = &[
    "ai", "c#", "cd", "ci", "db", "dl", "f#", "go", "id", "io", "ip", "js", "kv", "ml", "mr", "os",
    "pr", "py", "qa", "qq", "rl", "rs", "tg", "ts", "ui", "ux", "v1", "v2", "v3",
];

// Sorted lexicographically for O(log n) `binary_search`; verified by unit test.
const GENERIC_GRAPH_SKIP: &[&str] = &[
    "assistant",
    "bug",
    "code",
    "error",
    "file",
    "general",
    "i",
    "issue",
    "me",
    "memory",
    "owner",
    "project",
    "repo",
    "self",
    "system",
    "test",
    "topic",
    "user",
    "you",
    "东西",
    "主人",
    "事情",
    "代码",
    "助手",
    "我",
    "文件",
    "测试",
    "用户",
    "系统",
    "自己",
    "问题",
    "项目",
];

pub(crate) fn is_han(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF
    )
}

pub(crate) fn is_zh_stop_char(ch: char) -> bool {
    ZH_STOP_CHARS.binary_search(&ch).is_ok()
}

pub(crate) fn is_en_stopword(token: &str) -> bool {
    EN_STOPWORDS.binary_search(&token).is_ok()
}

pub(crate) fn is_generic_graph_term(norm: &str) -> bool {
    GENERIC_GRAPH_SKIP.binary_search(&norm).is_ok()
}

pub(crate) fn normalize_content(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    normalize_content_into(s, &mut out);
    out
}

pub(crate) fn normalize_content_into(s: &str, out: &mut String) {
    out.clear();
    let trimmed = s.trim();
    let stripped = trimmed.strip_prefix("- ").unwrap_or(trimmed);
    if stripped.is_ascii() {
        let mut prev_space = true;
        for &b in stripped.as_bytes() {
            if b.is_ascii_whitespace() || b == 0x0B {
                if !prev_space {
                    out.push(' ');
                    prev_space = true;
                }
            } else {
                out.push(b.to_ascii_lowercase() as char);
                prev_space = false;
            }
        }
        if out.ends_with(' ') {
            out.pop();
        }
        return;
    }
    let lowered = stripped.to_lowercase();
    let mut prev_space = true;
    for ch in lowered.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
}

pub(crate) fn normalize_entity_name(s: &str) -> String {
    s.trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '“' | '”' | '‘' | '’' | '《' | '》'))
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Checks whether an entity refers to the speaker/owner themselves (binds namespace + subject_id).
pub(crate) fn is_self_reference(norm_name: &str, subject_id: &str) -> bool {
    let subj_norm = subject_id.trim().to_ascii_lowercase();
    matches!(
        norm_name,
        "i" | "me" | "my" | "myself" | "owner" | "user" | "我" | "本人" | "主人" | "自己"
    ) || (!subj_norm.is_empty() && norm_name == subj_norm)
}

/// Tokenizes text into normalized BM25 terms:
/// - Splits ASCII identifiers on separators, underscores, dots, slashes, and camelCase boundaries
/// - Retains full compound paths/identifiers alongside split components
/// - Keeps 2-char high-value technical abbreviations (`ai`, `ts`, `db`, `rs`, `qq`, ...)
/// - Extracts contiguous CJK runs (up to 4-char tokens) plus non-stop singletons for short queries
pub(crate) fn tokenize_bm25(text: &str, drop_stopwords: bool) -> Vec<String> {
    let mut out = Vec::new();
    for_each_bm25_token(text, drop_stopwords, |tok| out.push(tok.to_owned()));
    out
}

/// Zero-allocation streaming variant of [`tokenize_bm25`], emitting borrowed normalized tokens in
/// identical order while reusing scratch buffers across the entire input string.
pub(crate) fn for_each_bm25_token(text: &str, drop_stopwords: bool, mut visit: impl FnMut(&str)) {
    let mut ascii_buf = String::new();
    let mut lower_buf = String::new();
    let mut part_buf = String::new();
    let mut han_buf = Vec::<char>::new();
    let mut han_str = String::new();

    let flush_ascii = |buf: &mut String,
                       lower_buf: &mut String,
                       part_buf: &mut String,
                       visit: &mut dyn FnMut(&str)| {
        if buf.is_empty() {
            return;
        }
        lower_buf.clear();
        let mut has_code_sep = false;
        let mut has_camel = false;
        let mut prev_lower = false;
        for &b in buf.as_bytes() {
            if matches!(b, b'_' | b'-' | b'/' | b'\\' | b'.') {
                has_code_sep = true;
            }
            if prev_lower && b.is_ascii_uppercase() {
                has_camel = true;
            }
            prev_lower = b.is_ascii_lowercase();
            lower_buf.push(b.to_ascii_lowercase() as char);
        }
        if should_keep_ascii_token(lower_buf, drop_stopwords) {
            visit(lower_buf);
        }
        if has_code_sep || has_camel {
            part_buf.clear();
            let mut prev_is_lower = false;
            for &b in buf.as_bytes() {
                if matches!(b, b'_' | b'-' | b'.' | b'/' | b'\\') {
                    if !part_buf.is_empty() {
                        if part_buf.as_str() != lower_buf.as_str()
                            && should_keep_ascii_token(part_buf, drop_stopwords)
                        {
                            visit(part_buf);
                        }
                        part_buf.clear();
                    }
                    prev_is_lower = false;
                    continue;
                }
                if b.is_ascii_uppercase() && prev_is_lower && !part_buf.is_empty() {
                    if part_buf.as_str() != lower_buf.as_str()
                        && should_keep_ascii_token(part_buf, drop_stopwords)
                    {
                        visit(part_buf);
                    }
                    part_buf.clear();
                }
                prev_is_lower = b.is_ascii_lowercase();
                part_buf.push(b.to_ascii_lowercase() as char);
            }
            if !part_buf.is_empty()
                && part_buf.as_str() != lower_buf.as_str()
                && should_keep_ascii_token(part_buf, drop_stopwords)
            {
                visit(part_buf);
            }
        }
        buf.clear();
    };

    let flush_han = |chars: &mut Vec<char>, han_str: &mut String, visit: &mut dyn FnMut(&str)| {
        if chars.is_empty() {
            return;
        }
        if chars.len() == 1 {
            if !drop_stopwords || !is_zh_stop_char(chars[0]) {
                let mut utf8 = [0u8; 4];
                visit(chars[0].encode_utf8(&mut utf8));
            }
            chars.clear();
            return;
        }
        // Emit full 3-4 char phrase (2-char runs are emitted once by `windows(2)` below).
        if (3..=4).contains(&chars.len()) {
            let all_stop = chars.iter().all(|c| is_zh_stop_char(*c));
            if !drop_stopwords || !all_stop {
                han_str.clear();
                for &c in chars.iter() {
                    han_str.push(c);
                }
                visit(han_str);
            }
        }
        for pair in chars.windows(2) {
            if drop_stopwords && is_zh_stop_char(pair[0]) && is_zh_stop_char(pair[1]) {
                continue;
            }
            han_str.clear();
            han_str.push(pair[0]);
            han_str.push(pair[1]);
            visit(han_str);
        }
        chars.clear();
    };

    for ch in text.chars() {
        if is_han(ch) {
            flush_ascii(&mut ascii_buf, &mut lower_buf, &mut part_buf, &mut visit);
            han_buf.push(ch);
        } else if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | '\\' | '#') {
            flush_han(&mut han_buf, &mut han_str, &mut visit);
            ascii_buf.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut lower_buf, &mut part_buf, &mut visit);
            flush_han(&mut han_buf, &mut han_str, &mut visit);
        }
    }
    flush_ascii(&mut ascii_buf, &mut lower_buf, &mut part_buf, &mut visit);
    flush_han(&mut han_buf, &mut han_str, &mut visit);
}

fn should_keep_ascii_token(lower: &str, drop_stopwords: bool) -> bool {
    let trimmed = lower.trim_matches(|c: char| matches!(c, '.' | '/' | '\\' | '-' | '_'));
    if trimmed.is_empty() {
        return false;
    }
    if drop_stopwords && is_en_stopword(trimmed) {
        return false;
    }
    if trimmed.len() >= 3 {
        return true;
    }
    SHORT_TECH_ALLOWLIST.binary_search(&trimmed).is_ok()
        || trimmed.bytes().all(|b| b.is_ascii_digit())
}

fn has_camel_boundary(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes
        .windows(2)
        .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase())
}

/// Zero-allocation streaming variant of [`extract_cjk2_bigrams`].
pub(crate) fn for_each_cjk2_bigram(text: &str, mut visit: impl FnMut(u32)) {
    let mut prev: Option<char> = None;
    for ch in text.chars() {
        if is_han(ch) && (ch as u32) <= 0xFFFF {
            if let Some(p) = prev
                && !(is_zh_stop_char(p) && is_zh_stop_char(ch))
            {
                visit(((p as u32) << 16) | (ch as u32));
            }
            prev = Some(ch);
        } else {
            prev = None;
        }
    }
}

/// Packs contiguous BMP Han character pairs into zero-allocation `u32` bigram keys,
/// skipping pairs where both characters are Chinese stopwords.
pub(crate) fn extract_cjk2_bigrams(text: &str) -> Vec<u32> {
    let mut out = Vec::new();
    for_each_cjk2_bigram(text, |key| out.push(key));
    out
}

/// Matches a normalized entity node name against a lowercased query:
/// - If node starts & ends with ASCII alphanumeric, enforces non-alphanumeric word boundaries on
///   both ends so short entities (`ai`, `cat`, `io`, `rs`) never false-match inside words.
/// - Non-ASCII (e.g. CJK) uses normal substring matching.
pub(crate) fn query_matches_node_name(query_lower: &str, node_norm: &str) -> bool {
    if node_norm.is_empty() || node_norm.chars().count() < 2 {
        return false;
    }
    let bytes = node_norm.as_bytes();
    let ascii_bounded = bytes.first().is_some_and(|b| b.is_ascii_alphanumeric())
        && bytes.last().is_some_and(|b| b.is_ascii_alphanumeric());

    if !ascii_bounded {
        return query_lower.contains(node_norm);
    }

    let q_bytes = query_lower.as_bytes();
    let mut offset = 0usize;
    while let Some(rel) = query_lower[offset..].find(node_norm) {
        let start = offset + rel;
        let end = start + node_norm.len();
        let left_ok = start == 0 || !q_bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == q_bytes.len() || !q_bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
        while offset < query_lower.len() && !query_lower.is_char_boundary(offset) {
            offset += 1;
        }
    }
    false
}

/// Deterministic fallback entity extractor (zero LLM calls):
/// extracts deep slot segments, quoted phrases, code paths/symbols, CamelCase identifiers,
/// and capitalized proper nouns.
pub(crate) fn extract_deterministic_entities(
    content: &str,
    memory_key: Option<&str>,
) -> Vec<String> {
    let mut seen = BTreeSet::new();

    if let Some(key) = memory_key {
        for seg in key.split('.') {
            let norm = normalize_entity_name(seg);
            if norm.len() >= 2 && !is_generic_graph_term(&norm) && !is_en_stopword(&norm) {
                seen.insert(norm);
            }
        }
    }

    for inner in extract_quoted_phrases(content) {
        if inner.chars().count() <= 40 && !is_generic_graph_term(&inner) {
            seen.insert(inner);
        }
    }

    // Code paths, crate/module names, CamelCase identifiers, and mid-sentence proper nouns.
    for (idx, raw_word) in content.split_whitespace().enumerate() {
        let trimmed = raw_word.trim_matches(|c: char| {
            !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '/' | '\\' | '.')
        });
        if trimmed.len() < 2 {
            continue;
        }
        let looks_like_code = trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.contains('_')
            || (trimmed.contains('.') && trimmed.chars().any(|c| c.is_ascii_alphabetic()))
            || has_camel_boundary(trimmed);
        if looks_like_code || is_non_initial_proper_noun(idx, trimmed) {
            let norm = trimmed.to_ascii_lowercase();
            if !is_generic_graph_term(&norm) && !is_en_stopword(&norm) {
                seen.insert(norm);
            }
        }
    }

    seen.into_iter().take(12).collect()
}

/// Extracts hard qualifiers (quoted strings, numeric specs, file paths, mid-sentence proper nouns)
/// that a pure-vector auto-recall path must not silently bypass.
pub(crate) fn extract_hard_qualifiers(query: &str) -> Vec<String> {
    let mut quals = extract_quoted_phrases(query);
    for (idx, raw) in query.split_whitespace().enumerate() {
        let trimmed = raw.trim_matches(|c: char| {
            !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '/' | '\\' | '.')
        });
        if trimmed.len() < 2 {
            continue;
        }
        let has_digit = trimmed.chars().any(|c| c.is_ascii_digit());
        let is_path = trimmed.contains('/') || trimmed.contains('\\') || trimmed.ends_with(".rs");
        if (has_digit && trimmed.len() >= 2) || is_path || is_non_initial_proper_noun(idx, trimmed)
        {
            quals.push(trimmed.to_ascii_lowercase());
        }
    }
    quals
}

fn extract_quoted_phrases(text: &str) -> Vec<String> {
    let mut phrases = Vec::new();
    for (open, close) in [('"', '"'), ('`', '`'), ('“', '”'), ('《', '》')] {
        let mut rest = text;
        while let Some(start) = rest.find(open) {
            let after = &rest[start + open.len_utf8()..];
            let Some(end) = after.find(close) else {
                break;
            };
            let inner = normalize_entity_name(&after[..end]);
            if inner.chars().count() >= 2 {
                phrases.push(inner);
            }
            rest = &after[end + close.len_utf8()..];
        }
    }
    phrases
}

fn is_non_initial_proper_noun(idx: usize, word: &str) -> bool {
    idx > 0
        && word.len() >= 3
        && word.as_bytes()[0].is_ascii_uppercase()
        && word[1..].chars().any(|c| c.is_ascii_lowercase())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TemporalIntent {
    None,
    RecentWindow { days: i64 },
    LatestFirst,
    EarliestFirst,
}

pub(crate) fn detect_temporal_intent(query: &str) -> TemporalIntent {
    let lower = query.to_ascii_lowercase();
    if query.contains("最早")
        || query.contains("第一次")
        || query.contains("最初")
        || lower.contains("earliest")
        || lower.contains("first time")
    {
        return TemporalIntent::EarliestFirst;
    }
    if query.contains("最近一次")
        || query.contains("上次")
        || query.contains("最新")
        || lower.contains("latest")
        || lower.contains("most recent")
        || lower.contains("last time")
    {
        return TemporalIntent::LatestFirst;
    }
    if query.contains("昨天") || lower.contains("yesterday") || query.contains("前天") {
        return TemporalIntent::RecentWindow { days: 3 };
    }
    if query.contains("上周") || query.contains("这周") || lower.contains("last week") {
        return TemporalIntent::RecentWindow { days: 14 };
    }
    if query.contains("上个月") || query.contains("上月") || lower.contains("last month") {
        return TemporalIntent::RecentWindow { days: 45 };
    }
    if query.contains("去年") || lower.contains("last year") {
        return TemporalIntent::RecentWindow { days: 400 };
    }
    TemporalIntent::None
}

/// Strips common channel/timestamp prefixes before running retrieval.
pub(crate) fn preprocess_recall_query(raw: &str) -> String {
    let mut s = raw.trim();
    // Strip leading bracketed metadata prefixes like `[2026-12-05 12:00]` or `[user:123]`,
    // while preserving user tags such as `[TODO]` or `[RFC]`.
    while s.starts_with('[') {
        if let Some(end) = s.find(']')
            && end < 48
        {
            let inner = &s[1..end];
            let looks_like_meta =
                inner.contains(':') || inner.as_bytes().first().is_some_and(|b| b.is_ascii_digit());
            if looks_like_meta {
                s = s[end + 1..].trim_start();
                continue;
            }
        }
        break;
    }
    s.to_owned()
}

pub(crate) fn is_skip_auto_recall_query(query: &str, min_chars: usize) -> Option<&'static str> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Some("empty_query");
    }
    if trimmed.starts_with('/') {
        return Some("slash_command");
    }
    if is_meta_memory_command(trimmed) {
        return Some("meta_memory_command");
    }
    let char_count = trimmed.chars().count();
    if char_count < min_chars {
        return Some("below_min_chars");
    }
    let lower = trimmed.to_ascii_lowercase();
    const CHITCHAT: &[&str] = &[
        "ok",
        "okay",
        "yes",
        "no",
        "thanks",
        "thank you",
        "hi",
        "hello",
        "hey",
        "ping",
        "pong",
        "好的",
        "好哒",
        "收到",
        "谢谢",
        "感谢",
        "哈哈",
        "哈哈哈",
        "嗯嗯",
        "行",
        "可以",
        "没问题",
        "你好",
        "在吗",
    ];
    if CHITCHAT.contains(&lower.as_str()) {
        return Some("chitchat");
    }
    None
}

/// Detects immediate device/tool/status commands that should block episodic reminiscences
/// unless the user explicitly mentions history cues.
pub(crate) fn is_immediate_tool_command(query: &str) -> bool {
    let lower = query.to_ascii_lowercase();
    let has_history_cue = query.contains("记得")
        || query.contains("上次")
        || query.contains("以前")
        || query.contains("之前")
        || query.contains("习惯")
        || lower.contains("remember")
        || lower.contains("last time")
        || lower.contains("before")
        || lower.contains("previously");
    if has_history_cue {
        return false;
    }
    const IMMEDIATE_PREFIXES: &[&str] = &[
        "查一下天气",
        "今天天气",
        "几点了",
        "现在时间",
        "帮我翻译",
        "计算",
        "运行 ",
        "执行 ",
        "check weather",
        "what time is it",
        "translate ",
        "run ",
        "cargo ",
        "git status",
        "git diff",
    ];
    IMMEDIATE_PREFIXES
        .iter()
        .any(|p| lower.starts_with(p) || query.starts_with(p))
}

/// Detects explicit "do not remember this" intent for same-turn suppression propagation.
pub(crate) fn is_do_not_remember_intent(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "别记住",
        "不要记住",
        "别记这个",
        "不要记这个",
        "别存记忆",
        "不要存进记忆",
        "这段不用记",
        "不要记录",
        "别记录",
        "don't remember",
        "do not remember",
        "don't save this",
        "do not save this",
        "off the record",
    ];
    PATTERNS
        .iter()
        .any(|p| text.contains(p) || lower.contains(p))
}

/// Detects meta-commands about managing memory so they don't pollute extracted facts.
pub(crate) fn is_meta_memory_command(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "查看记忆",
        "删除记忆",
        "清理记忆",
        "清空记忆",
        "搜索记忆",
        "回滚画像",
        "撤销删除记忆",
        "list memories",
        "delete memory",
        "clear memory",
        "forget memory",
    ];
    PATTERNS
        .iter()
        .any(|p| text.contains(p) || lower.contains(p))
}

pub(crate) fn token_jaccard_sets(a: &HashSet<String>, b: &HashSet<String>) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let inter = small.iter().filter(|tok| large.contains(*tok)).count();
    let union = a.len() + b.len() - inter;
    inter as f32 / union as f32
}

/// Pre-tokenized target for scanning many candidate strings against a Jaccard threshold while
/// skipping candidate `HashSet` construction whenever the upper bound `|A ∩ B| / |A|` is already
/// below `min_score`.
pub(crate) struct TokenJaccardMatcher {
    token_to_id: HashMap<String, usize>,
    matched_gen: Vec<u32>,
    generation: u32,
    scratch_old: HashSet<String>,
}

impl TokenJaccardMatcher {
    pub(crate) fn new(target: &str) -> Self {
        let mut token_to_id = HashMap::new();
        for_each_bm25_token(target, true, |tok| {
            let next_id = token_to_id.len();
            if !token_to_id.contains_key(tok) {
                token_to_id.insert(tok.to_owned(), next_id);
            }
        });
        let matched_gen = vec![0u32; token_to_id.len()];
        Self {
            token_to_id,
            matched_gen,
            generation: 0,
            scratch_old: HashSet::new(),
        }
    }

    /// Returns exact Jaccard similarity iff it is `>= min_score`, otherwise `None`.
    pub(crate) fn score_if_at_least(&mut self, candidate: &str, min_score: f32) -> Option<f32> {
        let target_len = self.token_to_id.len();
        if target_len == 0 {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.matched_gen.fill(0);
            self.generation = 1;
        }
        let cur_gen = self.generation;
        let mut inter = 0usize;
        let mut has_any_token = false;
        for_each_bm25_token(candidate, true, |tok| {
            has_any_token = true;
            if let Some(&idx) = self.token_to_id.get(tok)
                && self.matched_gen[idx] != cur_gen
            {
                self.matched_gen[idx] = cur_gen;
                inter += 1;
            }
        });
        if !has_any_token || (inter as f32 / target_len as f32) < min_score {
            return None;
        }
        self.scratch_old.clear();
        for_each_bm25_token(candidate, true, |tok| {
            if !self.scratch_old.contains(tok) {
                self.scratch_old.insert(tok.to_owned());
            }
        });
        let union = target_len + self.scratch_old.len() - inter;
        if union == 0 {
            return None;
        }
        let score = inter as f32 / union as f32;
        (score >= min_score).then_some(score)
    }
}

#[cfg(test)]
pub(crate) fn token_jaccard(a: &str, b: &str) -> f32 {
    let sa: HashSet<String> = tokenize_bm25(a, true).into_iter().collect();
    let sb: HashSet<String> = tokenize_bm25(b, true).into_iter().collect();
    token_jaccard_sets(&sa, &sb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_word_boundary_blocks_short_entity_false_matches() {
        assert!(!query_matches_node_name("he said hello", "ai"));
        assert!(!query_matches_node_name("vacation time", "cat"));
        assert!(!query_matches_node_name("start now", "art"));
        assert!(query_matches_node_name("using ai tools", "ai"));
        assert!(query_matches_node_name("my cat sleeps", "cat"));
        assert!(query_matches_node_name("周明远养了一只柯基", "周明远"));
        assert!(query_matches_node_name("周明远养了一只柯基", "柯基"));
    }

    #[test]
    fn cjk2_bigrams_and_code_identifiers_tokenize_cleanly() {
        let bigrams = extract_cjk2_bigrams("梅拉妮喜欢喝美式咖啡");
        assert!(!bigrams.is_empty());
        let key_mei_la = (('梅' as u32) << 16) | ('拉' as u32);
        assert!(bigrams.contains(&key_mei_la));

        let tokens = tokenize_bm25("SessionPrefsCache uses rusqlite for ts and db", true);
        assert!(tokens.contains(&"session".to_owned()));
        assert!(tokens.contains(&"prefs".to_owned()));
        assert!(tokens.contains(&"cache".to_owned()));
        assert!(tokens.contains(&"rusqlite".to_owned()));
        assert!(tokens.contains(&"ts".to_owned()));
        assert!(tokens.contains(&"db".to_owned()));
    }

    #[test]
    fn suppression_and_temporal_detectors_work() {
        assert!(is_do_not_remember_intent("这件事你别记住，只是随口一说"));
        assert!(is_do_not_remember_intent("Please keep this off the record"));
        assert_eq!(
            detect_temporal_intent("我上次去医院是什么时候"),
            TemporalIntent::LatestFirst
        );
        assert_eq!(
            detect_temporal_intent("上周讨论的架构方案"),
            TemporalIntent::RecentWindow { days: 14 }
        );
    }

    #[test]
    fn normalize_content_matches_str_lowercase_and_whitespace_for_vtab_and_final_sigma() {
        for input in [
            "a\u{000b}b",
            "  - Hello\t\u{000b}\nWorld  ",
            "  - ΟΔΥΣΣΕΥΣ  ",
            "中文\u{3000}ΟΔΥΣΣΕΥΣ\n\t测试",
        ] {
            let trimmed = input.trim();
            let stripped = trimmed.strip_prefix("- ").unwrap_or(trimmed);
            let expected = stripped
                .to_lowercase()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            assert_eq!(normalize_content(input), expected, "input={input:?}");
        }
    }

    #[test]
    fn two_char_han_bigram_is_not_double_counted_and_code_brackets_are_preserved() {
        let two_char = tokenize_bm25("咖啡", true);
        assert_eq!(two_char, vec!["咖啡".to_owned()]);

        let four_char = tokenize_bm25("美式咖啡", true);
        assert_eq!(
            four_char,
            vec![
                "美式咖啡".to_owned(),
                "美式".to_owned(),
                "式咖".to_owned(),
                "咖啡".to_owned(),
            ]
        );

        assert_eq!(
            preprocess_recall_query("[TODO] fix auth race"),
            "[TODO] fix auth race"
        );
        assert_eq!(
            preprocess_recall_query("[RFC] memory architecture"),
            "[RFC] memory architecture"
        );
        assert_eq!(
            preprocess_recall_query("[2026-12-05 12:00] hello world"),
            "hello world"
        );
        assert_eq!(
            preprocess_recall_query("[meta:qq] hello world"),
            "hello world"
        );
    }

    #[test]
    fn static_lookup_tables_are_strictly_sorted_and_matcher_matches_exact_jaccard() {
        assert!(EN_STOPWORDS.windows(2).all(|w| w[0] < w[1]));
        assert!(ZH_STOP_CHARS.windows(2).all(|w| w[0] < w[1]));
        assert!(SHORT_TECH_ALLOWLIST.windows(2).all(|w| w[0] < w[1]));
        assert!(GENERIC_GRAPH_SKIP.windows(2).all(|w| w[0] < w[1]));

        let target = normalize_content("  - Rust Compiler Borrow Checker Optimization  ");
        assert_eq!(target, "rust compiler borrow checker optimization");
        let mut matcher = TokenJaccardMatcher::new(&target);
        let similar = normalize_content("rust compiler borrow checker latency");
        let unrelated = normalize_content("totally different frontend widget");
        let expected_sim = token_jaccard(&target, &similar);
        assert!((matcher.score_if_at_least(&similar, 0.5).unwrap() - expected_sim).abs() < 1e-6);
        assert!(matcher.score_if_at_least(&unrelated, 0.5).is_none());
    }
}
