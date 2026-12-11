use astrcode_core::tool::{ToolDefinition, ToolOrigin, ToolPromptMetadata, ToolPromptTag};

use super::SystemPromptInput;

const TOOL_GUIDANCE_BASE: &str = "Read before you write; search before you ask.\nMatching \
                                  workflow → `Skill` | Substantial independent subtask → `agent`";
const TOOL_GUIDANCE_WITH_DEFERRED_MCP: &str =
    "Read before you write; search before you ask.\nMatching workflow → `Skill` | Deferred MCP → \
     `tool_search_tool` (not for local tools) | Substantial independent subtask → `agent`";
const TOOL_SECTION_BUILTIN: &str = "Built-in Tools";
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

    let is_collab = |tool: &ToolDefinition| {
        input
            .tool_prompt_metadata
            .get(&tool.name)
            .is_some_and(|metadata| metadata.has_tag(ToolPromptTag::Collaboration))
    };
    let is_deferred = |tool: &ToolDefinition| {
        input
            .tool_prompt_metadata
            .get(&tool.name)
            .and_then(|metadata| metadata.deferred_discovery_group.as_deref())
            .is_some()
    };

    let mut builtin_tools = Vec::new();
    let mut collab = Vec::new();
    let mut deferred_tools = Vec::new();
    let mut extension_tools = Vec::new();
    for tool in input.tools {
        if is_collab(tool) {
            collab.push(tool);
        } else if is_deferred(tool) {
            deferred_tools.push(tool);
        } else {
            match tool.origin {
                ToolOrigin::Bundled => builtin_tools.push(tool),
                ToolOrigin::Extension => extension_tools.push(tool),
            }
        }
    }

    let mut lines = Vec::new();
    if !builtin_tools.is_empty() {
        push_tool_section(&mut lines, TOOL_SECTION_BUILTIN, None);
        push_tool_list_entries(&mut lines, &builtin_tools);
    }

    if !collab.is_empty() {
        push_tool_section(
            &mut lines,
            TOOL_SECTION_AGENT_COLLABORATION,
            Some(TOOL_AGENT_COLLABORATION_GUIDANCE),
        );
        push_tool_list_entries(&mut lines, &collab);
    }

    let has_deferred_mcp = !deferred_tools.is_empty();
    if has_deferred_mcp {
        push_tool_section(
            &mut lines,
            TOOL_SECTION_EXTERNAL_MCP,
            Some(TOOL_DEFERRED_MCP_GUIDANCE),
        );
        for tool in &deferred_tools {
            if let Some(summary) = concise_deferred_summary(&tool.description) {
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

    use super::*;

    fn make_tool(name: &str, description: &str, origin: ToolOrigin) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: description.into(),
            parameters: Default::default(),
            strict: false,
            origin,
        }
    }

    fn base_input<'a>(
        tools: &'a [ToolDefinition],
        metadata: HashMap<String, ToolPromptMetadata>,
    ) -> SystemPromptInput<'a> {
        SystemPromptInput {
            working_dir: "/test".into(),
            os: "linux".into(),
            shell: "bash".into(),
            current_date: None,
            git_context: None,
            gh_cli_available: false,
            identity: None,
            user_rules: None,
            project_rules: None,
            tools,
            tool_prompt_metadata: metadata,
            extension_blocks: Vec::new(),
            extra_instructions: None,
        }
    }

    #[test]
    fn classifies_by_origin_and_deferred_metadata_not_name_prefix() {
        let tools = [
            make_tool("read", "Read files.", ToolOrigin::Bundled),
            make_tool("shell", "Run shell.", ToolOrigin::Bundled),
            make_tool(
                "mcp__eager_local",
                "Local tool whose name starts with mcp__.",
                ToolOrigin::Bundled,
            ),
            make_tool(
                "remote_lookup",
                "Deferred remote tool without mcp__ prefix.",
                ToolOrigin::Extension,
            ),
            make_tool(
                "custom_ext_tool",
                "Regular extension tool.",
                ToolOrigin::Extension,
            ),
            make_tool("agent", "Delegate work.", ToolOrigin::Bundled),
        ];
        let metadata = HashMap::from([
            (
                "remote_lookup".into(),
                ToolPromptMetadata::default().deferred_discovery_group("mcp"),
            ),
            (
                "agent".into(),
                ToolPromptMetadata::new("").prompt_tag(ToolPromptTag::Collaboration),
            ),
        ]);
        let summary = tool_summary(&base_input(&tools, metadata)).expect("tool summary");

        let builtin_pos = summary.find("Built-in Tools").expect("Built-in Tools");
        let collab_pos = summary
            .find("Agent Collaboration Tools")
            .expect("Agent Collaboration Tools");
        let mcp_pos = summary
            .find("External MCP Tools")
            .expect("External MCP Tools");
        let ext_pos = summary.find("Extension Tools").expect("Extension Tools");

        assert!(builtin_pos < collab_pos);
        assert!(collab_pos < mcp_pos);
        assert!(mcp_pos < ext_pos);

        let builtin_section = &summary[builtin_pos..collab_pos];
        assert!(builtin_section.contains("- `read`"));
        assert!(builtin_section.contains("- `shell`"));
        assert!(builtin_section.contains("- `mcp__eager_local`"));
        assert!(!builtin_section.contains("custom_ext_tool"));

        let mcp_section = &summary[mcp_pos..ext_pos];
        assert!(
            mcp_section.contains("- `remote_lookup` — Deferred remote tool without mcp__ prefix.")
        );
        assert!(!mcp_section.contains("mcp__eager_local"));

        let ext_section = &summary[ext_pos..];
        assert!(ext_section.contains("- `custom_ext_tool`"));
        assert!(!ext_section.contains("- `read`"));
    }

    #[test]
    fn bundled_only_tools_do_not_emit_extension_tools_section() {
        let tools = [
            make_tool("read", "Read files.", ToolOrigin::Bundled),
            make_tool("write", "Write files.", ToolOrigin::Bundled),
        ];
        let summary = tool_summary(&base_input(&tools, HashMap::new())).expect("tool summary");
        assert!(summary.contains("Built-in Tools"));
        assert!(summary.contains("- `read`"));
        assert!(summary.contains("- `write`"));
        assert!(!summary.contains("Extension Tools"));
        assert!(!summary.contains("External MCP Tools"));
    }
}
