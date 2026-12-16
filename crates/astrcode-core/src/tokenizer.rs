//! Shared single-column pre-tokenizer powered by `jieba-rs` and `stop-words` for SQLite FTS5
//! and in-memory BM25 search.
//!
//! Shared between kernel session message indexing (`astrcode-storage`), memory retrieval
//! (`astrcode-extension-memory`), and MCP tool search (`astrcode-extension-mcp`, via
//! `astrcode-extension-sdk::tokenizer`):
//! - Indexing (`tokenize_for_index` / `tokenize_search_terms`): uses `jieba.cut_for_search` on CJK
//!   runs (preserving full words and fine-grained sub-words) plus code-identifier splitting
//!   (`snake_case`, `camelCase`, `::`, file paths) preserving both canonical forms and sub-words.
//! - Querying (`tokenize_query`): uses `jieba.tag` on CJK runs to drop closed-class grammatical
//!   parts of speech (`u*`, `y`, `c`, `p`, `r`, `e`, `o`, `w`, `x`, `zg`) alongside standard
//!   `stop-words` filtering for Chinese/English function words, while preserving code identifiers
//!   and generating syntax-injection-safe FTS5 `MATCH` expressions.

use std::{collections::HashSet, sync::OnceLock};

use jieba_rs::Jieba;

/// Version tag bumped whenever tokenization output changes (triggers FTS rebuilds).
pub const TOKENIZER_VERSION: &str = "jieba-v2";

static JIEBA: OnceLock<Jieba> = OnceLock::new();
static EN_STOPWORDS: OnceLock<HashSet<&'static str>> = OnceLock::new();
static ZH_STOPWORDS: OnceLock<HashSet<&'static str>> = OnceLock::new();

fn jieba() -> &'static Jieba {
    JIEBA.get_or_init(Jieba::new)
}

fn en_stopwords() -> &'static HashSet<&'static str> {
    EN_STOPWORDS.get_or_init(|| {
        stop_words::get(stop_words::Language::English)
            .iter()
            .copied()
            .collect()
    })
}

fn zh_stopwords() -> &'static HashSet<&'static str> {
    ZH_STOPWORDS.get_or_init(|| {
        stop_words::get(stop_words::Language::Chinese)
            .iter()
            .copied()
            .collect()
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryTokens {
    /// Deduplicated query tokens targeting the single `terms` FTS5 column.
    pub tokens: Vec<String>,
}

impl QueryTokens {
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// Builds a syntax-injection-safe FTS5 MATCH expression (`OR`-joined double-quoted terms).
    pub fn to_fts5_match(&self) -> Option<String> {
        if self.tokens.is_empty() {
            return None;
        }
        let terms: Vec<String> = self
            .tokens
            .iter()
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect();
        Some(terms.join(" OR "))
    }
}

/// Tokenizes document content (plus optional secondary metadata such as `topic`) into a single
/// search-term stream for FTS5 indexing without dropping content or sub-words.
pub fn tokenize_for_index(content: &str, extra: Option<&str>) -> Vec<String> {
    let mut tokens = Vec::new();
    tokenize_index_into(content, &mut tokens);
    if let Some(extra) = extra.map(str::trim).filter(|t| !t.is_empty()) {
        tokenize_index_into(extra, &mut tokens);
    }
    tokens
}

/// Lightweight tokenization helper for non-FTS5 BM25 search (e.g. MCP tool search), preserving
/// term frequencies across CJK words, camelCase/snake_case identifiers, and paths.
pub fn tokenize_search_terms(text: &str) -> Vec<String> {
    tokenize_for_index(text, None)
}

/// Tokenizes a user/tool search query into deduplicated high-signal terms, filtering CJK
/// closed-class POS tags and standard stop words while keeping meaningful content words and
/// code identifiers.
pub fn tokenize_query(query: &str) -> QueryTokens {
    let mut tokens = Vec::new();
    tokenize_query_into(query, &mut tokens);
    QueryTokens {
        tokens: dedup_preserve_order(tokens),
    }
}

/// Tokenizes candidate text into the deduplicated set of index terms for lexical coverage checks.
pub fn candidate_token_set(content: &str, extra: Option<&str>) -> HashSet<String> {
    tokenize_for_index(content, extra).into_iter().collect()
}

fn tokenize_index_into(text: &str, out: &mut Vec<String>) {
    let jb = jieba();
    let zh_stops = zh_stopwords();
    let mut iter = text.char_indices().peekable();
    while let Some(&(start, ch)) = iter.peek() {
        if is_cjk(ch) {
            let mut end = start + ch.len_utf8();
            iter.next();
            while let Some(&(idx, next_ch)) = iter.peek() {
                if !is_cjk(next_ch) {
                    break;
                }
                end = idx + next_ch.len_utf8();
                iter.next();
            }
            let run = &text[start..end];
            let mut seen_chars = HashSet::new();
            let mut extra_chars = Vec::new();
            for token in jb.cut_for_search(run, true) {
                let word = token.word.trim();
                if !word.is_empty() {
                    let char_count = word.chars().count();
                    out.push(word.to_owned());
                    // Index non-stopword single Han characters from multi-character words so
                    // single-character queries (e.g. "猫" -> "橘猫") and OOV splits still match
                    // without polluting multi-character token DF/IDF in FTS5.
                    if char_count > 1 {
                        for c in word.chars() {
                            if is_cjk(c) && seen_chars.insert(c) {
                                let mut buf = [0u8; 4];
                                let s = c.encode_utf8(&mut buf);
                                if !zh_stops.contains(s) {
                                    extra_chars.push(s.to_owned());
                                }
                            }
                        }
                    }
                }
            }
            out.extend(extra_chars);
        } else if is_ident_or_path_start(ch) {
            let mut end = start + ch.len_utf8();
            iter.next();
            while let Some(&(idx, next_ch)) = iter.peek() {
                if !is_ident_or_path_char(next_ch) {
                    break;
                }
                end = idx + next_ch.len_utf8();
                iter.next();
            }
            emit_code_and_latin_tokens(&text[start..end], out, false);
        } else if ch.is_alphanumeric() {
            let mut end = start + ch.len_utf8();
            iter.next();
            while let Some(&(idx, next_ch)) = iter.peek() {
                if !next_ch.is_alphanumeric() || is_cjk(next_ch) || next_ch.is_ascii() {
                    break;
                }
                end = idx + next_ch.len_utf8();
                iter.next();
            }
            let lowered = text[start..end].to_lowercase();
            if !lowered.is_empty() {
                out.push(lowered);
            }
        } else {
            iter.next();
        }
    }
}

fn tokenize_query_into(text: &str, out: &mut Vec<String>) {
    let jb = jieba();
    let zh_stops = zh_stopwords();
    let mut iter = text.char_indices().peekable();
    while let Some(&(start, ch)) = iter.peek() {
        if is_cjk(ch) {
            let mut end = start + ch.len_utf8();
            iter.next();
            while let Some(&(idx, next_ch)) = iter.peek() {
                if !is_cjk(next_ch) {
                    break;
                }
                end = idx + next_ch.len_utf8();
                iter.next();
            }
            let run = &text[start..end];
            for tagged in jb.tag(run, true) {
                let word = tagged.word.trim();
                if word.is_empty()
                    || is_closed_class_zh_pos(tagged.tag)
                    || (!is_zh_content_pos(tagged.tag) && zh_stops.contains(word))
                {
                    continue;
                }
                out.push(word.to_owned());
                // For multi-character compounds (e.g. "记忆系统"), also include fine-grained
                // `cut_for_search` sub-words so queries match documents mentioning component terms
                // while keeping exact-compound matches at 100% coverage.
                if word.chars().count() >= 3 {
                    for sub in jb.cut_for_search(word, false) {
                        let sub_w = sub.word.trim();
                        if !sub_w.is_empty() && sub_w != word && !zh_stops.contains(sub_w) {
                            out.push(sub_w.to_owned());
                        }
                    }
                }
            }
        } else if is_ident_or_path_start(ch) {
            let mut end = start + ch.len_utf8();
            iter.next();
            while let Some(&(idx, next_ch)) = iter.peek() {
                if !is_ident_or_path_char(next_ch) {
                    break;
                }
                end = idx + next_ch.len_utf8();
                iter.next();
            }
            emit_code_and_latin_tokens(&text[start..end], out, true);
        } else if ch.is_alphanumeric() {
            let mut end = start + ch.len_utf8();
            iter.next();
            while let Some(&(idx, next_ch)) = iter.peek() {
                if !next_ch.is_alphanumeric() || is_cjk(next_ch) || next_ch.is_ascii() {
                    break;
                }
                end = idx + next_ch.len_utf8();
                iter.next();
            }
            let lowered = text[start..end].to_lowercase();
            if !lowered.is_empty() {
                out.push(lowered);
            }
        } else {
            iter.next();
        }
    }
}

/// Returns true for closed-class Chinese grammatical POS tags emitted by `jieba-rs`
/// (particles `u*`, modal particles `y`/`zg`, conjunctions `c`, prepositions `p`,
/// pronouns `r`, interjections `e`, onomatopoeia `o`, punctuation/non-morpheme `w`/`x`).
fn is_closed_class_zh_pos(tag: &str) -> bool {
    tag.starts_with('u') || matches!(tag, "y" | "c" | "p" | "r" | "e" | "o" | "w" | "x" | "zg")
}

/// Returns true for open-class nominal / temporal POS tags that must not be dropped by broad
/// Chinese stop-word lists (which otherwise include content words like "今天", "任务", "问题").
fn is_zh_content_pos(tag: &str) -> bool {
    tag.starts_with('n') || matches!(tag, "t" | "eng")
}

fn emit_code_and_latin_tokens(raw: &str, out: &mut Vec<String>, filter_stopwords: bool) {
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
        .replace(['/', '\\', ':', '.', '-'], "_");
    if is_valid_latin_token(
        &canonical_full,
        filter_stopwords && !has_structural_sep && !has_camel,
    ) {
        out.push(canonical_full.clone());
    }
    if !has_structural_sep && !has_camel {
        return;
    }

    // Split on path / namespace separators first so `astrcode::config::load_config` and
    // `src/auth_handler.rs` preserve both full segment identifiers (`load_config`, `auth_handler`)
    // and their sub-words (`load`, `config`, `auth`, `handler`). Sub-parts of compound code
    // identifiers are never dropped by natural-language stop-word lists.
    for path_seg in trimmed.split(['/', '\\', ':', '.']) {
        if path_seg.is_empty() {
            continue;
        }
        let path_seg_lower = path_seg.to_ascii_lowercase().replace('-', "_");
        if path_seg_lower != canonical_full && is_valid_latin_token(&path_seg_lower, false) {
            out.push(path_seg_lower.clone());
        }
        for segment in path_seg.split(['_', '-']) {
            if segment.is_empty() {
                continue;
            }
            let seg_lower = segment.to_ascii_lowercase();
            let sub_parts = split_camel_case(segment);
            let is_camel = sub_parts.len() > 1;
            if seg_lower != path_seg_lower
                && seg_lower != canonical_full
                && is_valid_latin_token(&seg_lower, false)
            {
                out.push(seg_lower.clone());
            }
            if is_camel {
                for part in sub_parts {
                    if part != seg_lower
                        && part != path_seg_lower
                        && part != canonical_full
                        && is_valid_latin_token(&part, false)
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

fn is_valid_latin_token(token: &str, filter_stopwords: bool) -> bool {
    if token.len() < 2 {
        return false;
    }
    if token.bytes().all(|b| b.is_ascii_digit()) && token.len() < 4 {
        return false;
    }
    if filter_stopwords && en_stopwords().contains(token) {
        return false;
    }
    true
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chinese_phrases_single_content_words_questions_and_chitchat_tokenize_cleanly() {
        let q_shanghai = tokenize_query("上海");
        assert_eq!(q_shanghai.tokens, vec!["上海"]);
        assert_eq!(q_shanghai.to_fts5_match().as_deref(), Some("\"上海\""));

        let q_mem = tokenize_query("记忆系统");
        assert!(q_mem.tokens.contains(&"记忆系统".to_owned()));
        assert!(q_mem.tokens.contains(&"记忆".to_owned()));
        assert!(q_mem.tokens.contains(&"系统".to_owned()));

        let q_cat = tokenize_query("猫");
        assert_eq!(q_cat.tokens, vec!["猫"]);
        assert_eq!(q_cat.to_fts5_match().as_deref(), Some("\"猫\""));

        // Question words / pronouns / particles must not dilute lexical coverage.
        let q_daughter = tokenize_query("我的女儿叫什么");
        assert_eq!(q_daughter.tokens, vec!["女儿"]);

        // Chinese nouns and time words must NOT be dropped by broad stop-word lists.
        let q_task = tokenize_query("今天有什么任务和问题");
        assert!(q_task.tokens.contains(&"今天".to_owned()));
        assert!(q_task.tokens.contains(&"任务".to_owned()));
        assert!(q_task.tokens.contains(&"问题".to_owned()));

        // English coding/domain words must NOT be stripped (NLTK compact list, not ISO-639).
        let q_code = tokenize_query("why did the system state change after line open run");
        for keep in ["system", "state", "change", "line", "open", "run"] {
            assert!(
                q_code.tokens.contains(&keep.to_owned()),
                "expected coding/domain word `{keep}` to be kept, got {:?}",
                q_code.tokens
            );
        }

        // Pure grammatical stop-word English and Chinese queries skip recall.
        assert!(tokenize_query("what is it and how are you").is_empty());
        assert!(tokenize_query("嗯啊，是的，怎么了").is_empty());
        assert!(tokenize_query("这个那个什么呢").is_empty());
    }

    #[test]
    fn code_identifiers_split_and_preserve_original() {
        let doc = tokenize_for_index(
            "SessionPrefsCache calls astrcode::config::load_config in src/auth_handler.rs",
            Some("pkg_manager"),
        );
        assert!(doc.contains(&"sessionprefscache".to_owned()));
        assert!(doc.contains(&"session".to_owned()));
        assert!(doc.contains(&"prefs".to_owned()));
        assert!(doc.contains(&"cache".to_owned()));
        assert!(doc.contains(&"astrcode".to_owned()));
        assert!(doc.contains(&"load_config".to_owned()));
        assert!(doc.contains(&"load".to_owned()));
        assert!(doc.contains(&"config".to_owned()));
        assert!(doc.contains(&"auth".to_owned()));
        assert!(doc.contains(&"handler".to_owned()));
        assert!(doc.contains(&"pkg_manager".to_owned()));
        assert!(doc.contains(&"manager".to_owned()));
    }

    #[test]
    fn fts5_escaping_prevents_syntax_injection() {
        let q = tokenize_query("foo:bar (baz) \"quoted\" OR NOT");
        let expr = q.to_fts5_match().unwrap();
        assert!(expr.contains("\"foo_bar\""));
        assert!(expr.contains("\"baz\""));
        assert!(!expr.contains("NOT"));
    }
}
