//! Deferred tool visibility for provider requests.

use std::collections::HashSet;

use astrcode_core::tool::{ToolDefinition, ToolPromptMetadata};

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
    let mut visible: Vec<ToolSnapshot> = tools
        .iter()
        .filter(|tool| !is_deferred_tool(tool) || is_deferred_gate(tool))
        .cloned()
        .collect();
    for active_name in active_deferred_tools {
        if let Some(tool) = tools.iter().find(|tool| {
            is_deferred_tool(tool)
                && !is_deferred_gate(tool)
                && tool.definition.name == *active_name
        }) {
            visible.push(tool.clone());
        }
    }
    visible
}

/// 激活新发现的 deferred 工具，按发现顺序返回本次新增的工具名（用于持久化）。
pub(crate) fn activate_deferred_tools(
    active_deferred_tools: &mut Vec<String>,
    tools: &[ToolSnapshot],
    discovered: Vec<String>,
) -> Vec<String> {
    let available = tools
        .iter()
        .filter(|tool| is_deferred_tool(tool) && !is_deferred_gate(tool))
        .map(|tool| tool.definition.name.as_str())
        .collect::<HashSet<_>>();
    let mut newly_activated = Vec::new();
    for name in discovered {
        if available.contains(name.as_str())
            && !active_deferred_tools
                .iter()
                .any(|existing| existing == &name)
        {
            active_deferred_tools.push(name.clone());
            newly_activated.push(name);
        }
    }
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
             matching `mcp__...` tool using the returned schema."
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
    fn activate_only_inserts_available_tools_in_order() {
        let tools = vec![deferred_snapshot("a", "g"), deferred_snapshot("b", "g")];
        let mut active = Vec::new();
        let added = activate_deferred_tools(
            &mut active,
            &tools,
            vec!["b".into(), "c".into(), "a".into(), "b".into()],
        );
        assert_eq!(added, vec!["b", "a"]);
        assert_eq!(active, vec!["b", "a"]);
    }

    #[test]
    fn activate_returns_empty_when_no_new_tools() {
        let tools = vec![deferred_snapshot("a", "g")];
        let mut active = vec!["a".to_string()];
        let added = activate_deferred_tools(&mut active, &tools, vec!["a".into()]);
        assert!(added.is_empty());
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
}
