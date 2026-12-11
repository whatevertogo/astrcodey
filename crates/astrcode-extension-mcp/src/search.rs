use std::collections::{HashMap, HashSet};

use astrcode_extension_sdk::tool::ToolDefinition;

pub(crate) const DEFAULT_MAX_RESULTS: usize = 5;
pub(crate) const MAX_RESULTS_LIMIT: usize = 10;
const MAX_DESCRIPTION_SUMMARY_CHARS: usize = 160;
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ToolSearchArgs {
    pub(crate) query: String,
    #[serde(default = "default_max_results")]
    pub(crate) max_results: usize,
}

#[derive(Debug)]
pub(crate) struct ToolSearchOutput {
    pub(crate) query: String,
    pub(crate) total_mcp_tools: usize,
    pub(crate) matches: Vec<ToolDefinition>,
}

pub(crate) fn search_mcp_tools(
    candidates: &[ToolDefinition],
    args: ToolSearchArgs,
) -> ToolSearchOutput {
    let query = args.query.trim().to_string();
    let max_results = args.max_results.clamp(1, MAX_RESULTS_LIMIT);

    let matches = if let Some(selected) = query.strip_prefix("select:") {
        select_tools(candidates, selected, max_results)
    } else {
        keyword_search(candidates, &query, max_results)
    };

    ToolSearchOutput {
        query,
        total_mcp_tools: candidates.len(),
        matches,
    }
}

/// 渲染精简的已加载工具清单：完整 JSON schema 已通过 `discovered_tools` 写入
/// provider 顶层 `tools[]`，此处不重复倾倒 `<functions>` JSON，避免双份 token 计费。
pub(crate) fn render_search_output(output: &ToolSearchOutput) -> String {
    if output.matches.is_empty() {
        return format!(
            "No matching MCP tools found for query '{}'. Total MCP tools searched: {}.",
            output.query, output.total_mcp_tools
        );
    }

    let mut rendered = format!(
        "Loaded {} MCP tool(s) for query '{}' (out of {} total) into the active tool list. Read \
         their full parameter schemas from the provider tool list and invoke them directly:",
        output.matches.len(),
        output.query,
        output.total_mcp_tools
    );
    for candidate in &output.matches {
        rendered.push_str("\n- `");
        rendered.push_str(&candidate.name);
        rendered.push('`');
        if let Some(summary) = concise_description(&candidate.description) {
            rendered.push_str(": ");
            rendered.push_str(&summary);
        }
    }
    rendered
}

fn select_tools(
    candidates: &[ToolDefinition],
    selected: &str,
    max_results: usize,
) -> Vec<ToolDefinition> {
    let mut matches = Vec::new();
    for name in selected
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let Some(candidate) = find_by_name(candidates, name) else {
            continue;
        };
        if !matches
            .iter()
            .any(|existing: &ToolDefinition| existing.name == candidate.name)
        {
            matches.push(candidate.clone());
        }
        if matches.len() >= max_results {
            break;
        }
    }
    matches
}

struct IndexedCandidate<'a> {
    definition: &'a ToolDefinition,
    name_tokens: Vec<String>,
    full_name: String,
    description_lower: String,
    desc_tf: HashMap<String, usize>,
    desc_len: usize,
}

fn keyword_search(
    candidates: &[ToolDefinition],
    query: &str,
    max_results: usize,
) -> Vec<ToolDefinition> {
    if candidates.is_empty() || query.is_empty() {
        return Vec::new();
    }
    if let Some(candidate) = find_by_name(candidates, query) {
        return vec![candidate.clone()];
    }
    let query_lower = query.to_lowercase();
    if query_lower.starts_with("mcp__") && query_lower.len() > "mcp__".len() {
        let prefix_matches = candidates
            .iter()
            .filter(|candidate| candidate.name.to_lowercase().starts_with(&query_lower))
            .take(max_results)
            .cloned()
            .collect::<Vec<_>>();
        if !prefix_matches.is_empty() {
            return prefix_matches;
        }
    }

    let mut required_terms = Vec::new();
    let mut raw_terms = Vec::new();
    for token in query.split_whitespace() {
        if let Some(req) = token.strip_prefix('+').filter(|req| !req.is_empty()) {
            required_terms.push((req.to_lowercase(), tokenize(req)));
            raw_terms.push(req);
        } else {
            raw_terms.push(token);
        }
    }
    let query_tokens: Vec<String> = raw_terms.iter().flat_map(|term| tokenize(term)).collect();
    let query_substrings: Vec<String> = raw_terms.iter().map(|term| term.to_lowercase()).collect();

    let indexed: Vec<IndexedCandidate<'_>> = candidates.iter().map(index_candidate).collect();
    let doc_count = indexed.len() as f64;
    let avg_desc_len = indexed.iter().map(|doc| doc.desc_len).sum::<usize>() as f64 / doc_count;
    let mut df: HashMap<&str, usize> = HashMap::new();
    for doc in &indexed {
        let unique: HashSet<&str> = doc
            .name_tokens
            .iter()
            .map(String::as_str)
            .chain(doc.desc_tf.keys().map(String::as_str))
            .collect();
        for token in unique {
            *df.entry(token).or_default() += 1;
        }
    }

    let mut scored = indexed
        .iter()
        .filter_map(|doc| {
            if !required_terms
                .iter()
                .all(|(raw, tokens)| candidate_matches_term(doc, raw, tokens))
            {
                return None;
            }
            let score = score_candidate(
                doc,
                &query_tokens,
                &query_substrings,
                &df,
                doc_count,
                avg_desc_len,
            );
            (score > 0.0).then_some((doc.definition, score))
        })
        .collect::<Vec<_>>();
    scored.sort_by(
        |(left_candidate, left_score), (right_candidate, right_score)| {
            right_score
                .total_cmp(left_score)
                .then_with(|| left_candidate.name.cmp(&right_candidate.name))
        },
    );
    scored
        .into_iter()
        .take(max_results)
        .map(|(candidate, _)| candidate.clone())
        .collect()
}

fn index_candidate(definition: &ToolDefinition) -> IndexedCandidate<'_> {
    let stripped_name = definition
        .name
        .strip_prefix("mcp__")
        .unwrap_or(&definition.name);
    let full_name = stripped_name
        .replace("__", " ")
        .replace('_', " ")
        .to_lowercase();
    let name_tokens = tokenize(stripped_name);
    let clean_desc = strip_mcp_description_prefix(&definition.description);
    let description_lower = clean_desc.to_lowercase();
    let desc_tokens = tokenize(clean_desc);
    let desc_len = desc_tokens.len();
    let mut desc_tf = HashMap::with_capacity(desc_tokens.len());
    for token in desc_tokens {
        *desc_tf.entry(token).or_default() += 1;
    }
    IndexedCandidate {
        definition,
        name_tokens,
        full_name,
        description_lower,
        desc_tf,
        desc_len,
    }
}

fn score_candidate(
    doc: &IndexedCandidate<'_>,
    query_tokens: &[String],
    query_substrings: &[String],
    df: &HashMap<&str, usize>,
    doc_count: f64,
    avg_desc_len: f64,
) -> f64 {
    let mut score = 0.0;
    for token in query_tokens {
        let token_df = df.get(token.as_str()).copied().unwrap_or(0) as f64;
        let idf = ((doc_count - token_df + 0.5) / (token_df + 0.5) + 1.0).ln();

        if doc.name_tokens.iter().any(|part| part == token) {
            score += 12.0 * idf;
        } else if doc
            .name_tokens
            .iter()
            .any(|part| part.contains(token.as_str()))
        {
            score += 5.0 * idf;
        } else if doc.full_name.contains(token.as_str()) {
            score += 3.0 * idf;
        }

        if let Some(&tf) = doc.desc_tf.get(token.as_str())
            && avg_desc_len > 0.0
        {
            let tf = tf as f64;
            let norm = 1.0 - BM25_B + BM25_B * (doc.desc_len as f64 / avg_desc_len);
            score += idf * (tf * (BM25_K1 + 1.0)) / (tf + BM25_K1 * norm);
        }
    }
    for term in query_substrings {
        if doc.description_lower.contains(term.as_str()) {
            score += 2.0;
        }
    }
    score
}

fn candidate_matches_term(
    doc: &IndexedCandidate<'_>,
    term_lower: &str,
    term_tokens: &[String],
) -> bool {
    doc.name_tokens.iter().any(|part| part.contains(term_lower))
        || doc.full_name.contains(term_lower)
        || doc.description_lower.contains(term_lower)
        || (!term_tokens.is_empty()
            && term_tokens.iter().all(|tok| {
                doc.name_tokens
                    .iter()
                    .any(|part| part.contains(tok.as_str()))
                    || doc.desc_tf.contains_key(tok.as_str())
            }))
}

/// 统一分词器：拆分驼峰与字母数字词，同时对 CJK 连续字符生成二元切词（单字保留原字），
/// 避免 ASCII 切词把中文描述与中文查询过滤为空。
fn tokenize(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if is_cjk(ch) {
            let start = i;
            while i < chars.len() && is_cjk(chars[i]) {
                i += 1;
            }
            let run = &chars[start..i];
            if run.len() == 1 {
                tokens.push(run[0].to_string());
            } else {
                for pair in run.windows(2) {
                    let mut bigram = String::with_capacity(6);
                    bigram.push(pair[0]);
                    bigram.push(pair[1]);
                    tokens.push(bigram);
                }
            }
        } else if ch.is_alphanumeric() {
            let mut word = String::new();
            while i < chars.len() && chars[i].is_alphanumeric() && !is_cjk(chars[i]) {
                let cur = chars[i];
                if !word.is_empty() && cur.is_uppercase() {
                    let prev_lower = chars[i - 1].is_lowercase() || chars[i - 1].is_numeric();
                    let next_lower = chars.get(i + 1).is_some_and(|next| next.is_lowercase());
                    if prev_lower || next_lower {
                        tokens.push(std::mem::take(&mut word));
                    }
                }
                word.extend(cur.to_lowercase());
                i += 1;
            }
            if !word.is_empty() {
                tokens.push(word);
            }
        } else {
            i += 1;
        }
    }
    tokens
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{AC00}'..='\u{D7AF}'
    )
}

fn find_by_name<'a>(candidates: &'a [ToolDefinition], name: &str) -> Option<&'a ToolDefinition> {
    candidates
        .iter()
        .find(|candidate| candidate.name.eq_ignore_ascii_case(name))
}

fn strip_mcp_description_prefix(description: &str) -> &str {
    let Some(rest) = description.strip_prefix("MCP tool from server '") else {
        return description;
    };
    let Some((_, tail)) = rest.split_once('\'') else {
        return description;
    };
    tail.strip_prefix(": ")
        .or_else(|| tail.strip_prefix('.'))
        .unwrap_or(tail)
        .trim()
}

fn concise_description(description: &str) -> Option<String> {
    let clean = strip_mcp_description_prefix(description);
    let first_line = clean.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut chars = first_line.chars();
    let truncated: String = chars.by_ref().take(MAX_DESCRIPTION_SUMMARY_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{truncated}..."))
    } else {
        Some(truncated)
    }
}

fn default_max_results() -> usize {
    DEFAULT_MAX_RESULTS
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::tool::ToolOrigin;
    use serde_json::json;

    use super::*;

    #[test]
    fn select_query_returns_exact_requested_tools() {
        let output = search_mcp_tools(
            &candidates(),
            ToolSearchArgs {
                query: "select:mcp__github__create_issue".into(),
                max_results: 5,
            },
        );
        assert_eq!(output.matches.len(), 1);
        assert_eq!(output.matches[0].name, "mcp__github__create_issue");
    }

    #[test]
    fn keyword_search_supports_required_terms_camelcase_and_cjk_descriptions() {
        let mut pool = candidates();
        pool.push(candidate(
            "mcp__web__web_reader",
            "Web",
            "Fetch and extract markdown content from web pages",
        ));
        pool.push(candidate(
            "mcp__feishu__read_doc",
            "Feishu",
            "读取飞书云文档内容与标题",
        ));

        let github = search_mcp_tools(
            &pool,
            ToolSearchArgs {
                query: "+github issue".into(),
                max_results: 5,
            },
        );
        assert_eq!(github.matches[0].name, "mcp__github__create_issue");

        let camel = search_mcp_tools(
            &pool,
            ToolSearchArgs {
                query: "webReader".into(),
                max_results: 5,
            },
        );
        assert_eq!(camel.matches[0].name, "mcp__web__web_reader");

        let cjk = search_mcp_tools(
            &pool,
            ToolSearchArgs {
                query: "飞书文档".into(),
                max_results: 5,
            },
        );
        assert_eq!(cjk.matches.len(), 1);
        assert_eq!(cjk.matches[0].name, "mcp__feishu__read_doc");
    }

    #[test]
    fn rendered_search_output_lists_loaded_tools_without_duplicating_json_schemas() {
        let mut tool = candidates().remove(0);
        tool.parameters = json!({
            "type": "object",
            "properties": { "title": { "type": "string" } },
            "required": ["title"]
        });
        let rendered = render_search_output(&ToolSearchOutput {
            query: "github".into(),
            total_mcp_tools: 1,
            matches: vec![tool],
        });
        assert!(rendered.contains("Loaded 1 MCP tool(s)"));
        assert!(rendered.contains("`mcp__github__create_issue`: Create Issue"));
        assert!(!rendered.contains("MCP tool from server"));
        assert!(!rendered.contains("<functions>"));
        assert!(!rendered.contains("\"parameters\""));
    }

    #[test]
    fn search_clamps_max_results_to_limit() {
        let many: Vec<ToolDefinition> = (0..15)
            .map(|i| candidate(&format!("mcp__github__tool_{i:02}"), "GitHub", "Tool"))
            .collect();
        let output = search_mcp_tools(
            &many,
            ToolSearchArgs {
                query: "github".into(),
                max_results: 50,
            },
        );
        assert_eq!(output.matches.len(), MAX_RESULTS_LIMIT);
    }

    fn candidates() -> Vec<ToolDefinition> {
        vec![
            candidate("mcp__github__create_issue", "GitHub", "Create Issue"),
            candidate("mcp__slack__send_message", "Slack", "Send Message"),
        ]
    }

    fn candidate(name: &str, server: &str, tool: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: format!("MCP tool from server '{server}': {tool}"),
            parameters: json!({"type": "object"}),
            strict: false,
            origin: ToolOrigin::Bundled,
        }
    }
}
