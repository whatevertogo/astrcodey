use astrcode_core::tool::{ToolDefinition, ToolPromptMetadata, ToolPromptTag};

use super::SystemPromptInput;

const TOOL_GUIDANCE_BASE: &str = "Read before you write; search before you ask.\nMatching \
                                  workflow → `Skill` | Substantial independent subtask → `agent`";
const TOOL_GUIDANCE_WITH_DEFERRED_MCP: &str =
    "Read before you write; search before you ask.\nMatching workflow → `Skill` | Deferred MCP → \
     `tool_search_tool` (not for local tools) | Substantial independent subtask → `agent`";
const TOOL_SECTION_AGENT_COLLABORATION: &str = "Agent Collaboration Tools";
const TOOL_SECTION_EXTERNAL_MCP: &str = "External MCP Tools";
const TOOL_SECTION_EXTENSION: &str = "Extension Tools";
const TOOL_AGENT_COLLABORATION_GUIDANCE: &str =
    "- `subagentType` from [Agents]; see detailed guide for delegation patterns.";
const TOOL_DEFERRED_MCP_GUIDANCE: &str = "- Listed as name + summary until loaded; call \
                                          `tool_search_tool` (or `select:name`) to load schemas \
                                          before invoking.";
const MAX_DEFERRED_SUMMARY_CHARS: usize = 80;

pub(super) fn tool_summary(input: &SystemPromptInput<'_>) -> Option<String> {
    if input.tools.is_empty() {
        return None;
    }

    let is_collab = |tool: &&ToolDefinition| {
        input
            .tool_prompt_metadata
            .get(&tool.name)
            .map(|metadata| metadata.has_tag(ToolPromptTag::Collaboration))
            .unwrap_or(false)
    };
    let mut collab = Vec::new();
    let mut mcp_tools = Vec::new();
    let mut extension_tools = Vec::new();
    for tool in input.tools {
        if is_collab(&tool) {
            collab.push(tool);
        } else if tool.name.starts_with("mcp__") {
            mcp_tools.push(tool);
        } else {
            extension_tools.push(tool);
        }
    }

    let mut lines = Vec::new();
    if !collab.is_empty() {
        push_tool_section(
            &mut lines,
            TOOL_SECTION_AGENT_COLLABORATION,
            Some(TOOL_AGENT_COLLABORATION_GUIDANCE),
        );
        push_tool_list_entries(&mut lines, &collab);
    }

    let mut has_deferred_mcp = false;
    if !mcp_tools.is_empty() {
        let is_deferred = |tool: &&ToolDefinition| {
            input
                .tool_prompt_metadata
                .get(&tool.name)
                .and_then(|metadata| metadata.deferred_discovery_group.as_deref())
                .is_some()
        };
        has_deferred_mcp = mcp_tools.iter().any(is_deferred);
        push_tool_section(
            &mut lines,
            TOOL_SECTION_EXTERNAL_MCP,
            has_deferred_mcp.then_some(TOOL_DEFERRED_MCP_GUIDANCE),
        );
        for tool in &mcp_tools {
            if is_deferred(tool)
                && let Some(summary) = concise_deferred_summary(&tool.description)
            {
                lines.push(format!("- `{}` — {summary}", tool.name));
            } else {
                lines.push(format!("- `{}`", tool.name));
            }
        }
    }

    if !extension_tools.is_empty() {
        push_tool_section(&mut lines, TOOL_SECTION_EXTENSION, None);
        push_tool_list_entries(&mut lines, &extension_tools);
    }

    let detailed_guides: Vec<_> = input
        .tools
        .iter()
        .filter_map(|tool| {
            let metadata = input.tool_prompt_metadata.get(&tool.name)?;
            if metadata.should_render_detailed_guide() {
                build_detailed_guide(metadata)
            } else {
                None
            }
        })
        .collect();
    if !detailed_guides.is_empty() {
        lines.push(String::new());
        for guide in detailed_guides {
            lines.push(String::new());
            lines.push(guide);
        }
    }

    let guidance = if has_deferred_mcp {
        TOOL_GUIDANCE_WITH_DEFERRED_MCP
    } else {
        TOOL_GUIDANCE_BASE
    };
    let body = format!("{guidance}\n\n{}", lines.join("\n"));
    Some(body.trim().to_string())
}

fn push_tool_section(lines: &mut Vec<String>, heading: &str, guidance: Option<&str>) {
    if !lines.is_empty() {
        lines.push(String::new());
    }
    lines.push(heading.to_string());
    if let Some(guidance) = guidance {
        lines.push(guidance.to_string());
    }
}

fn push_tool_list_entries(lines: &mut Vec<String>, tools: &[&ToolDefinition]) {
    for tool in tools {
        lines.push(format!("- `{}`", tool.name));
    }
}

fn concise_deferred_summary(description: &str) -> Option<String> {
    let trimmed = match description.strip_prefix("MCP tool from server '") {
        Some(rest) => rest
            .split_once('\'')
            .map(|(_, tail)| {
                tail.strip_prefix(": ")
                    .or_else(|| tail.strip_prefix('.'))
                    .unwrap_or(tail)
            })
            .unwrap_or(description),
        None => description,
    };
    let first_line = trimmed
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let mut chars = first_line.chars();
    let summary: String = chars.by_ref().take(MAX_DEFERRED_SUMMARY_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{summary}..."))
    } else {
        Some(summary)
    }
}

fn build_detailed_guide(metadata: &ToolPromptMetadata) -> Option<String> {
    let mut parts = vec![metadata.guide.clone()];
    if !metadata.caveats.is_empty() {
        parts.push(format!(
            "Caveats:\n{}",
            metadata
                .caveats
                .iter()
                .map(|caveat| format!("- {caveat}"))
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    if !metadata.examples.is_empty() {
        parts.push(format!(
            "Examples:\n{}",
            metadata
                .examples
                .iter()
                .map(|example| format!("- {example}"))
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    let body = parts.join("\n\n");
    (!body.trim().is_empty()).then_some(body)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use astrcode_core::tool::ToolOrigin;

    use super::*;

    #[test]
    fn deferred_mcp_entries_show_concise_summary_while_resident_entries_stay_compact() {
        let tools = vec![
            ToolDefinition {
                name: "mcp__github__create_issue".into(),
                description: "MCP tool from server 'GitHub': Create a new repository issue\nMore \
                              details..."
                    .into(),
                parameters: serde_json::json!({}),
                strict: false,
                origin: ToolOrigin::Bundled,
            },
            ToolDefinition {
                name: "mcp__demo__ping".into(),
                description: "MCP tool from server 'demo': Ping server".into(),
                parameters: serde_json::json!({}),
                strict: false,
                origin: ToolOrigin::Bundled,
            },
        ];
        let input = SystemPromptInput {
            working_dir: "/w".into(),
            os: "linux".into(),
            shell: "bash".into(),
            gh_cli_available: false,
            identity: None,
            user_rules: None,
            project_rules: None,
            tools: &tools,
            tool_prompt_metadata: HashMap::from([(
                "mcp__github__create_issue".into(),
                ToolPromptMetadata::default().deferred_discovery_group("mcp"),
            )]),
            extension_blocks: Vec::new(),
            extra_instructions: None,
        };
        let rendered = tool_summary(&input).unwrap();
        assert!(rendered.contains("- `mcp__github__create_issue` — Create a new repository issue"));
        assert!(!rendered.contains("MCP tool from server"));
        assert!(
            rendered.contains("- `mcp__demo__ping`\n") || rendered.ends_with("- `mcp__demo__ping`")
        );
    }
}
