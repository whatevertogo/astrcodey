//! Deferred tool visibility for provider requests.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use astrcode_core::{
    llm::{LlmContent, LlmMessage},
    tool::{ToolDefinition, ToolPromptMetadata},
};

#[derive(Clone)]
pub(crate) struct ToolSnapshot {
    pub definition: ToolDefinition,
    pub prompt_metadata: Option<ToolPromptMetadata>,
}

impl ToolSnapshot {
    pub(crate) fn definitions(tools: &[Self]) -> Vec<ToolDefinition> {
        tools.iter().map(|tool| tool.definition.clone()).collect()
    }
}

/// 构造发送给 provider 的工具列表：常驻工具与 discovery gate 维持注册表顺序在前，
/// 已激活的 deferred 工具按激活顺序追加在末尾，保证已有前缀不因中途激活而移位。
pub(crate) fn provider_visible_tools(
    tools: &[ToolSnapshot],
    active_deferred_tools: &[String],
) -> Vec<ToolSnapshot> {
    let mut visible = Vec::with_capacity(tools.len());
    let mut deferred_by_name: HashMap<&str, &ToolSnapshot> = HashMap::new();
    for tool in tools {
        if !is_deferred_tool(tool) || is_deferred_gate(tool) {
            visible.push(tool.clone());
        } else {
            deferred_by_name.insert(tool.definition.name.as_str(), tool);
        }
    }
    for active_name in active_deferred_tools {
        if let Some(tool) = deferred_by_name.get(active_name.as_str()) {
            visible.push((*tool).clone());
        }
    }
    visible
}

/// 提取全部可延迟加载的工具定义（按注册表/发现顺序保持静态稳定），供支持原生
/// `defer_loading: true` 的 provider 放在顶层 `tools[]` 尾部而不随激活改写前缀。
pub(crate) fn deferred_tool_definitions(tools: &[ToolSnapshot]) -> Vec<ToolDefinition> {
    tools
        .iter()
        .filter(|tool| is_deferred_tool(tool) && !is_deferred_gate(tool))
        .map(|tool| tool.definition.clone())
        .collect()
}

/// 为支持原生 `defer_loading` + `tool_reference` 的 provider 拆分 `(eager_tools, deferred_tools)`：
///
/// - 已通过 `messages` 中的 `LlmContent::ToolReference` 展开的延迟工具继续留在 `deferred_tools`
///   （保持顶层 `tools[]` 与首轮完全一致，零缓存击穿）；
/// - 已激活但在 compact 后失去历史 `ToolReference` 的工具提升进 `eager_tools`（`defer_loading:
///   false`）， 避免压缩后模型丢失已激活工具 schema。
pub(crate) fn split_native_deferred_tools(
    visible_tools: &Arc<[ToolDefinition]>,
    deferred_catalog: &Arc<[ToolDefinition]>,
    messages: &[Arc<LlmMessage>],
) -> (Arc<[ToolDefinition]>, Arc<[ToolDefinition]>) {
    if deferred_catalog.is_empty() {
        return (Arc::clone(visible_tools), Arc::from([]));
    }
    let referenced: HashSet<&str> = messages
        .iter()
        .flat_map(|msg| msg.content.iter())
        .filter_map(|content| match content {
            LlmContent::ToolReference { tool_name } => Some(tool_name.as_str()),
            _ => None,
        })
        .collect();
    let catalog_names: HashSet<&str> = deferred_catalog
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();

    let drop_from_visible = visible_tools.iter().any(|tool| {
        catalog_names.contains(tool.name.as_str()) && referenced.contains(tool.name.as_str())
    });
    let eager: Arc<[ToolDefinition]> = if drop_from_visible {
        visible_tools
            .iter()
            .filter(|tool| {
                !(catalog_names.contains(tool.name.as_str())
                    && referenced.contains(tool.name.as_str()))
            })
            .cloned()
            .collect::<Vec<_>>()
            .into()
    } else {
        Arc::clone(visible_tools)
    };
    let eager_names: HashSet<&str> = eager.iter().map(|tool| tool.name.as_str()).collect();
    let drop_from_deferred = deferred_catalog
        .iter()
        .any(|tool| eager_names.contains(tool.name.as_str()));
    let deferred: Arc<[ToolDefinition]> = if drop_from_deferred {
        deferred_catalog
            .iter()
            .filter(|tool| !eager_names.contains(tool.name.as_str()))
            .cloned()
            .collect::<Vec<_>>()
            .into()
    } else {
        Arc::clone(deferred_catalog)
    };
    (eager, deferred)
}

/// 计算本次可新激活的 deferred 工具列表（按发现顺序去重，不修改当前激活状态）。
pub(crate) fn plan_deferred_tool_activations(
    active_deferred_tools: &[String],
    tools: &[ToolSnapshot],
    discovered: &[String],
) -> Vec<String> {
    let mut available: HashSet<&str> = tools
        .iter()
        .filter(|tool| is_deferred_tool(tool) && !is_deferred_gate(tool))
        .map(|tool| tool.definition.name.as_str())
        .collect();
    for existing in active_deferred_tools {
        available.remove(existing.as_str());
    }
    let mut newly_activated = Vec::new();
    for name in discovered {
        if available.remove(name.as_str()) {
            newly_activated.push(name.clone());
        }
    }
    newly_activated
}

/// 激活新发现的 deferred 工具，按发现顺序返回本次新增的工具名（用于持久化）。
pub(crate) fn activate_deferred_tools(
    active_deferred_tools: &mut Vec<String>,
    tools: &[ToolSnapshot],
    discovered: Vec<String>,
) -> Vec<String> {
    let newly_activated = plan_deferred_tool_activations(active_deferred_tools, tools, &discovered);
    active_deferred_tools.extend(newly_activated.iter().cloned());
    newly_activated
}

pub(crate) fn tool_is_visible(tools: &[ToolDefinition], name: &str) -> bool {
    tools.iter().any(|tool| tool.name == name)
}

/// 常见误用工具名 → 本环境实际工具名。
const TOOL_ALIASES: &[(&str, &str)] = &[
    ("find", "glob"),
    ("glob_file_search", "glob"),
    ("list_files", "glob"),
    ("read_file", "read"),
    ("readfile", "read"),
    ("write_file", "write"),
    ("writefile", "write"),
];

pub(crate) fn suggest_tool_alias(requested: &str) -> Option<&'static str> {
    TOOL_ALIASES
        .iter()
        .find(|(alias, _)| requested.eq_ignore_ascii_case(alias))
        .map(|(_, target)| *target)
}

fn visible_tool_names_hint(visible_tools: &[ToolDefinition]) -> String {
    if visible_tools.is_empty() {
        return String::new();
    }
    let names: Vec<&str> = visible_tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    if names.len() <= 12 {
        format!(" Available tools: {}.", names.join(", "))
    } else {
        format!(
            " Available tools include: {} ({} total).",
            names[..10].join(", "),
            names.len()
        )
    }
}

/// 工具不在当前 turn 可见列表中时的 LLM 可见指引。
pub(crate) fn unavailable_tool_guidance(
    requested: &str,
    visible_tools: &[ToolDefinition],
    is_registered: bool,
) -> String {
    let visible = tool_is_visible(visible_tools, requested);

    if is_registered && !visible {
        return format!(
            "Tool `{requested}` is registered but not loaded for this turn yet. For external MCP \
             tools, call `tool_search_tool` with a keyword from the tool name, then call the \
             matching `mcp__...` tool using its schema from the provider tool list."
        );
    }

    if let Some(alias) = suggest_tool_alias(requested)
        && tool_is_visible(visible_tools, alias)
    {
        return format!(
            "Tool `{requested}` does not exist in this session. Use `{alias}` instead and read \
             its schema from the provider tool list."
        );
    }

    let mut message = format!("Tool `{requested}` is not available in this session.");
    message.push_str(&visible_tool_names_hint(visible_tools));
    message.push_str(" Use exact tool names from the provider tool list.");
    message
}

fn is_deferred_tool(tool: &ToolSnapshot) -> bool {
    tool.prompt_metadata
        .as_ref()
        .and_then(|metadata| metadata.deferred_discovery_group.as_ref())
        .is_some()
}

fn is_deferred_gate(tool: &ToolSnapshot) -> bool {
    tool.prompt_metadata
        .as_ref()
        .and_then(|metadata| metadata.deferred_discovery_gate.as_ref())
        .is_some()
}

#[cfg(test)]
mod tests {
    use astrcode_core::tool::{ToolDefinition, ToolOrigin, ToolPromptMetadata};

    use super::*;

    fn def(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: String::new(),
            parameters: serde_json::json!({}),
            strict: false,
            origin: ToolOrigin::Bundled,
        }
    }

    fn plain_snapshot(name: &str) -> ToolSnapshot {
        ToolSnapshot {
            definition: def(name),
            prompt_metadata: None,
        }
    }

    fn deferred_snapshot(name: &str, group: &str) -> ToolSnapshot {
        ToolSnapshot {
            definition: def(name),
            prompt_metadata: Some(ToolPromptMetadata::default().deferred_discovery_group(group)),
        }
    }

    fn gate_snapshot(name: &str, gate: &str) -> ToolSnapshot {
        ToolSnapshot {
            definition: def(name),
            prompt_metadata: Some(ToolPromptMetadata::default().deferred_discovery_gate(gate)),
        }
    }

    #[test]
    fn provider_visible_tools_follow_visibility_and_append_order_rules() {
        let cases = [
            (
                vec![plain_snapshot("read"), plain_snapshot("write")],
                Vec::new(),
                vec!["read", "write"],
            ),
            (
                vec![
                    plain_snapshot("read"),
                    deferred_snapshot("mcp_tool", "group-a"),
                ],
                Vec::new(),
                vec!["read"],
            ),
            (
                vec![
                    deferred_snapshot("mcp_alpha", "group-a"),
                    plain_snapshot("read"),
                    deferred_snapshot("mcp_zeta", "group-a"),
                    plain_snapshot("write"),
                ],
                vec!["mcp_zeta".to_string(), "mcp_alpha".to_string()],
                // 常驻工具保持原位，已激活的 deferred 工具按激活顺序追加在末尾。
                vec!["read", "write", "mcp_zeta", "mcp_alpha"],
            ),
            (
                vec![
                    deferred_snapshot("mcp_tool", "group-a"),
                    gate_snapshot("discover", "group-a"),
                ],
                Vec::new(),
                vec!["discover"],
            ),
        ];

        for (tools, active, expected) in cases {
            let visible = provider_visible_tools(&tools, &active);
            let names = visible
                .iter()
                .map(|tool| tool.definition.name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(names, expected);
        }
    }

    #[test]
    fn activate_inserts_available_tools_in_order_and_skips_duplicates() {
        let tools = vec![deferred_snapshot("a", "g"), deferred_snapshot("b", "g")];
        let mut active = Vec::new();
        let added = activate_deferred_tools(
            &mut active,
            &tools,
            vec!["b".into(), "c".into(), "a".into(), "b".into()],
        );
        assert_eq!(added, vec!["b", "a"]);
        assert_eq!(active, vec!["b", "a"]);

        let repeated = activate_deferred_tools(&mut active, &tools, vec!["a".into(), "b".into()]);
        assert!(repeated.is_empty());
    }

    #[test]
    fn visibility_aliases_and_unavailable_guidance_cover_each_resolution_path() {
        let visible = vec![
            def("glob"),
            def("grep"),
            def("read"),
            def("tool_search_tool"),
        ];
        assert!(tool_is_visible(&visible, "read"));
        assert!(!tool_is_visible(&visible, "shell"));
        assert_eq!(suggest_tool_alias("find"), Some("glob"));
        assert_eq!(suggest_tool_alias("list_files"), Some("glob"));
        assert_eq!(suggest_tool_alias("read_file"), Some("read"));
        assert_eq!(suggest_tool_alias("shell"), None);

        let legacy = unavailable_tool_guidance("find", &visible, false);
        assert!(legacy.contains("glob"));
        assert!(!legacy.contains("not loaded for this turn"));

        // Do not suggest an alias that is itself hidden from this restricted session.
        let hidden_alias = unavailable_tool_guidance("write_file", &visible, false);
        assert!(!hidden_alias.contains("Use `write` instead"));

        let deferred = unavailable_tool_guidance("mcp__demo__search", &visible, true);
        assert!(deferred.contains("tool_search_tool"));
        assert!(deferred.contains("not loaded for this turn"));

        let unknown = unavailable_tool_guidance("missing_tool", &visible, false);
        assert!(unknown.contains("Available tools"));
        assert!(unknown.contains("glob"));
    }

    #[test]
    fn split_native_deferred_tools_keeps_wire_tools_static_until_compacted() {
        let catalog: Arc<[ToolDefinition]> = Arc::from([def("mcp__a"), def("mcp__b")]);
        let base: Arc<[ToolDefinition]> = Arc::from([def("read"), def("tool_search_tool")]);
        let active: Arc<[ToolDefinition]> =
            Arc::from([def("read"), def("tool_search_tool"), def("mcp__b")]);
        let names = |list: Arc<[ToolDefinition]>| -> Vec<String> {
            list.iter().map(|t| t.name.clone()).collect()
        };
        let ref_msg = Arc::new(LlmMessage {
            role: astrcode_core::llm::LlmRole::Tool,
            content: vec![
                LlmContent::ToolResult {
                    tool_call_id: "c1".into(),
                    content: "loaded".into(),
                    is_error: false,
                },
                LlmContent::ToolReference {
                    tool_name: "mcp__b".into(),
                },
            ],
            name: None,
            reasoning_content: None,
        });

        let (e1, d1) = split_native_deferred_tools(&base, &catalog, &[]);
        let (e2, d2) = split_native_deferred_tools(&active, &catalog, &[ref_msg]);
        let (e3, d3) = split_native_deferred_tools(
            &active,
            &catalog,
            &[Arc::new(LlmMessage::user("summary"))],
        );

        assert_eq!(names(e1), vec!["read", "tool_search_tool"]);
        assert_eq!(names(d1), vec!["mcp__a", "mcp__b"]);
        assert_eq!(names(e2), vec!["read", "tool_search_tool"]);
        assert_eq!(names(d2), vec!["mcp__a", "mcp__b"]);
        assert_eq!(names(e3), vec!["read", "tool_search_tool", "mcp__b"]);
        assert_eq!(names(d3), vec!["mcp__a"]);
    }
}
