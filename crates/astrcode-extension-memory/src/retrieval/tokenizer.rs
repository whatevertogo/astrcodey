//! Versioned two-column pre-tokenizer (`bi` + `uni`) re-exported from `astrcode-extension-sdk`,
//! plus memory-specific suppression intent detection.

pub(crate) use astrcode_extension_sdk::tokenizer::{
    QueryColumn, QueryTokens, TOKENIZER_VERSION, candidate_token_set, tokenize_for_index,
    tokenize_query,
};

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
    fn shared_tokenizer_handles_chinese_and_code_identifiers() {
        let q2 = tokenize_query("上海");
        assert_eq!(q2.column, QueryColumn::Bi);
        assert_eq!(q2.tokens, vec!["上海"]);
        assert_eq!(q2.to_fts5_match().as_deref(), Some("{bi} : (\"上海\")"));

        let q1 = tokenize_query("猫");
        assert_eq!(q1.column, QueryColumn::Uni);
        assert_eq!(q1.tokens, vec!["猫"]);

        let doc = tokenize_for_index(
            "SessionPrefsCache calls astrcode::config::load_config",
            Some("pkg_manager"),
        );
        assert!(doc.bi.contains(&"sessionprefscache".to_owned()));
        assert!(doc.bi.contains(&"load_config".to_owned()));
        assert!(doc.bi.contains(&"pkg_manager".to_owned()));
    }

    #[test]
    fn detects_do_not_remember_intent() {
        assert!(is_do_not_remember_intent("这段不用记，临时聊聊"));
        assert!(is_do_not_remember_intent("Please keep this OFF THE RECORD"));
        assert!(!is_do_not_remember_intent("以后统一使用 pnpm"));
    }
}
