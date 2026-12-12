//! Versioned two-column pre-tokenizer (`bi` + `uni`) for FTS5 and lexical gating.

use std::collections::HashSet;

/// Bump whenever tokenization output changes; triggers automatic background FTS rebuild.
pub(crate) const TOKENIZER_VERSION: &str = "v2.2";

const EN_STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "been", "being", "but", "by", "can", "could", "did",
    "do", "does", "done", "for", "from", "get", "got", "had", "has", "have", "he", "her", "here",
    "hers", "him", "his", "how", "i", "if", "in", "into", "is", "it", "its", "just", "let", "like",
    "make", "may", "me", "might", "more", "most", "much", "must", "my", "no", "not", "now", "of",
    "ok", "okay", "on", "one", "only", "or", "other", "our", "out", "over", "please", "really",
    "said", "same", "say", "see", "she", "should", "so", "some", "still", "such", "take", "tell",
    "than", "thanks", "that", "the", "their", "them", "then", "there", "these", "they", "thing",
    "things", "think", "this", "those", "through", "to", "too", "up", "us", "use", "very", "want",
    "was", "way", "we", "well", "were", "what", "when", "where", "which", "who", "why", "will",
    "with", "would", "yes", "you", "your",
];

const ZH_STOP_BIGRAMS: &[&str] = &[
    "我们", "你们", "他们", "她们", "这个", "那个", "这些", "那些", "可以", "需要", "没有", "什么",
    "怎么", "好的", "继续", "就是", "还是", "已经", "应该", "因为", "所以", "如果", "但是", "然后",
    "一下", "时候", "是的", "嗯嗯", "收到", "明白", "知道", "觉得", "谢谢", "麻烦", "帮我", "请问",
    "还有", "这样", "那样", "这里", "那里",
];

const ZH_SINGLE_STOPWORDS: &[char] = &[
    '的', '了', '和', '是', '在', '我', '你', '他', '她', '它', '们', '这', '那', '有', '不', '就',
    '也', '都', '很', '啊', '呀', '吗', '呢', '吧', '哦', '嗯', '好', '行', '对',
];

/// Grammatical particles that split adjacent CJK bigram windows so boundary noise like
/// `"红的"`, `"的职"`, `"业是"`, `"么定"` never inflates OOV query IDF mass.
const ZH_PARTICLE_BREAKS: &[char] = &[
    '的', '了', '是', '吗', '呢', '吧', '啊', '呀', '哦', '嗯', '嘛', '么',
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TokenizedDoc {
    /// Main search tokens: CJK bigrams, lowercased non-stopword English words, and split code identifiers.
    pub bi: Vec<String>,
    /// Single CJK characters, indexed exclusively in the `uni` column for 1-character queries.
    pub uni: Vec<String>,
}

impl TokenizedDoc {
    pub(crate) fn bi_fts_text(&self) -> String {
        self.bi.join(" ")
    }

    pub(crate) fn uni_fts_text(&self) -> String {
        self.uni.join(" ")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryColumn {
    Bi,
    Uni,
}

impl QueryColumn {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Bi => "bi",
            Self::Uni => "uni",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueryTokens {
    pub column: QueryColumn,
    /// Deduplicated query tokens targeting `column`.
    pub tokens: Vec<String>,
}

impl QueryTokens {
    pub(crate) fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// Builds a syntax-injection-safe FTS5 MATCH expression scoped to `self.column`.
    pub(crate) fn to_fts5_match(&self) -> Option<String> {
        if self.tokens.is_empty() {
            return None;
        }
        let terms: Vec<String> = self
            .tokens
            .iter()
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect();
        Some(format!(
            "{{{}}} : ({})",
            self.column.as_str(),
            terms.join(" OR ")
        ))
    }
}

/// Tokenizes record content (plus optional `topic` as index key) into `bi` and `uni` columns.
pub(crate) fn tokenize_for_index(content: &str, topic: Option<&str>) -> TokenizedDoc {
    let mut bi = Vec::new();
    let mut uni = Vec::new();
    extract_into(content, &mut bi, &mut uni, true);
    if let Some(topic) = topic.map(str::trim).filter(|t| !t.is_empty()) {
        extract_into(topic, &mut bi, &mut uni, true);
    }
    TokenizedDoc { bi, uni }
}

/// Tokenizes a user/tool search query, automatically selecting `bi` or `uni` (single-Han query).
pub(crate) fn tokenize_query(query: &str) -> QueryTokens {
    let mut bi = Vec::new();
    let mut uni = Vec::new();
    extract_into(query, &mut bi, &mut uni, false);

    let bi_dedup = dedup_preserve_order(bi);
    if !bi_dedup.is_empty() {
        return QueryTokens {
            column: QueryColumn::Bi,
            tokens: bi_dedup,
        };
    }

    let uni_dedup: Vec<String> = dedup_preserve_order(uni)
        .into_iter()
        .filter(|s| {
            let mut chars = s.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => !ZH_SINGLE_STOPWORDS.contains(&c),
                _ => false,
            }
        })
        .collect();
    if uni_dedup.len() == 1 {
        return QueryTokens {
            column: QueryColumn::Uni,
            tokens: uni_dedup,
        };
    }

    QueryTokens {
        column: QueryColumn::Bi,
        tokens: Vec::new(),
    }
}

/// Tokenizes a candidate record into the deduplicated set of tokens for `column` (for Rust-side
/// IDF-weighted lexical coverage gating).
pub(crate) fn candidate_token_set(
    content: &str,
    topic: Option<&str>,
    column: QueryColumn,
) -> HashSet<String> {
    let doc = tokenize_for_index(content, topic);
    match column {
        QueryColumn::Bi => doc.bi.into_iter().collect(),
        QueryColumn::Uni => doc.uni.into_iter().collect(),
    }
}

fn extract_into(text: &str, bi: &mut Vec<String>, uni: &mut Vec<String>, keep_duplicates: bool) {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if is_cjk(chars[i]) {
            let start = i;
            while i < chars.len() && is_cjk(chars[i]) {
                i += 1;
            }
            let run = &chars[start..i];
            for &ch in run {
                uni.push(ch.to_string());
            }
            if run.len() >= 2 {
                for w in run.windows(2) {
                    if ZH_PARTICLE_BREAKS.contains(&w[0]) || ZH_PARTICLE_BREAKS.contains(&w[1]) {
                        continue;
                    }
                    let mut gram = String::with_capacity(6);
                    gram.push(w[0]);
                    gram.push(w[1]);
                    if !is_zh_stop_bigram(&gram) {
                        bi.push(gram);
                    }
                }
            }
        } else if is_ident_or_path_start(chars[i]) {
            let start = i;
            while i < chars.len() && is_ident_or_path_char(chars[i]) {
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            emit_code_and_latin_tokens(&raw, bi);
        } else {
            i += 1;
        }
    }
    if !keep_duplicates {
        *bi = dedup_preserve_order(std::mem::take(bi));
        *uni = dedup_preserve_order(std::mem::take(uni));
    }
}

fn emit_code_and_latin_tokens(raw: &str, out: &mut Vec<String>) {
    let trimmed = raw.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    if trimmed.is_empty() {
        return;
    }
    let lower_full = trimmed.to_ascii_lowercase();
    let has_structural_sep = trimmed
        .chars()
        .any(|c| matches!(c, '_' | '-' | '/' | '\\' | ':' | '.'));
    let has_camel = trimmed.chars().any(|c| c.is_ascii_uppercase())
        && trimmed.chars().any(|c| c.is_ascii_lowercase());

    // Preserve full normalized token (useful for exact paths, `snake_case`, `foo::bar`, crates).
    let canonical_full = lower_full
        .replace("::", "_")
        .replace(['/', '\\', '.', '-'], "_");
    if is_valid_latin_token(&canonical_full) {
        out.push(canonical_full.clone());
    }
    if !has_structural_sep && !has_camel {
        return;
    }

    // Split on path / namespace separators first so `astrcode::config::load_config` and
    // `src/auth_handler.rs` preserve both full segment identifiers (`load_config`, `auth_handler`)
    // and their sub-words (`load`, `config`, `auth`, `handler`).
    for path_seg in trimmed.split(['/', '\\', ':', '.']) {
        if path_seg.is_empty() {
            continue;
        }
        let path_seg_lower = path_seg.to_ascii_lowercase().replace('-', "_");
        if path_seg_lower != canonical_full && is_valid_latin_token(&path_seg_lower) {
            out.push(path_seg_lower.clone());
        }
        for segment in path_seg.split(['_', '-']) {
            if segment.is_empty() {
                continue;
            }
            let seg_lower = segment.to_ascii_lowercase();
            if seg_lower != path_seg_lower
                && seg_lower != canonical_full
                && is_valid_latin_token(&seg_lower)
            {
                out.push(seg_lower.clone());
            }
            let sub_parts = split_camel_case(segment);
            if sub_parts.len() > 1 {
                for part in sub_parts {
                    if part != seg_lower
                        && part != path_seg_lower
                        && part != canonical_full
                        && is_valid_latin_token(&part)
                    {
                        out.push(part);
                    }
                }
            }
        }
    }
}

fn split_camel_case(segment: &str) -> Vec<String> {
    let chars: Vec<char> = segment.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut start = 0;
    for i in 1..chars.len() {
        let prev = chars[i - 1];
        let curr = chars[i];
        let next = chars.get(i + 1).copied();
        let boundary = (prev.is_ascii_lowercase() && curr.is_ascii_uppercase())
            || (prev.is_ascii_alphabetic() && curr.is_ascii_digit())
            || (prev.is_ascii_digit() && curr.is_ascii_alphabetic())
            || (prev.is_ascii_uppercase()
                && curr.is_ascii_uppercase()
                && next.is_some_and(|n| n.is_ascii_lowercase()));
        if boundary {
            let token: String = chars[start..i].iter().collect();
            parts.push(token.to_ascii_lowercase());
            start = i;
        }
    }
    let tail: String = chars[start..].iter().collect();
    parts.push(tail.to_ascii_lowercase());
    parts
}

fn is_valid_latin_token(token: &str) -> bool {
    if token.len() < 2 {
        return false;
    }
    if token.bytes().all(|b| b.is_ascii_digit()) && token.len() < 4 {
        return false;
    }
    !EN_STOPWORDS.contains(&token)
}

fn is_zh_stop_bigram(gram: &str) -> bool {
    ZH_STOP_BIGRAMS.contains(&gram)
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF
    )
}

fn is_ident_or_path_start(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_ident_or_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/' | '\\' | ':' | '.')
}

fn dedup_preserve_order(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_char_chinese_and_single_char_queries_route_to_correct_columns() {
        let q2 = tokenize_query("上海");
        assert_eq!(q2.column, QueryColumn::Bi);
        assert_eq!(q2.tokens, vec!["上海"]);
        assert_eq!(q2.to_fts5_match().as_deref(), Some("{bi} : (\"上海\")"));

        let q1 = tokenize_query("猫");
        assert_eq!(q1.column, QueryColumn::Uni);
        assert_eq!(q1.tokens, vec!["猫"]);
        assert_eq!(q1.to_fts5_match().as_deref(), Some("{uni} : (\"猫\")"));

        // Stopword-only queries produce empty token list and skip L2 recall.
        assert!(tokenize_query("好的，继续").is_empty());
        assert!(tokenize_query("ok thanks").is_empty());
    }

    #[test]
    fn code_identifiers_split_and_preserve_original() {
        let doc = tokenize_for_index(
            "SessionPrefsCache calls astrcode::config::load_config in src/auth_handler.rs",
            Some("pkg_manager"),
        );
        assert!(doc.bi.contains(&"sessionprefscache".to_owned()));
        assert!(doc.bi.contains(&"session".to_owned()));
        assert!(doc.bi.contains(&"prefs".to_owned()));
        assert!(doc.bi.contains(&"cache".to_owned()));
        assert!(doc.bi.contains(&"astrcode".to_owned()));
        assert!(doc.bi.contains(&"load_config".to_owned()));
        assert!(doc.bi.contains(&"load".to_owned()));
        assert!(doc.bi.contains(&"config".to_owned()));
        assert!(doc.bi.contains(&"auth".to_owned()));
        assert!(doc.bi.contains(&"handler".to_owned()));
        assert!(doc.bi.contains(&"pkg_manager".to_owned()));
        assert!(doc.bi.contains(&"manager".to_owned()));
    }

    #[test]
    fn fts5_escaping_prevents_syntax_injection() {
        let q = tokenize_query("foo:bar (baz) \"quoted\" OR NOT");
        let expr = q.to_fts5_match().unwrap();
        assert!(expr.starts_with("{bi} : ("));
        assert!(!expr.contains("NOT"));
    }
}
