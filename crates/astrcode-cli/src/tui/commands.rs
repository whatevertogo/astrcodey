//! Slash commands, command palette registry, and extension keybinding lookup.

use std::collections::HashSet;

/// Descriptor for a slash command shown in the `/` popup and `Ctrl+P` palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlashCommandSpec {
    pub(crate) name: String,
    pub(crate) usage: String,
    pub(crate) description: String,
    pub(crate) needs_argument: bool,
    pub(crate) category: &'static str,
}

/// Extension-registered shortcut binding from `InteractiveCommandSurface`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegisteredKeybinding {
    pub(crate) key: String,
    pub(crate) command: String,
    pub(crate) arguments: String,
}

/// Parsed slash command intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SlashCommand {
    New,
    Resume(String),
    Fork,
    Model,
    Theme,
    Tools,
    Thinking,
    Clear,
    Copy,
    Settings,
    Help,
    Quit,
    Extension { name: String, arguments: String },
}

/// Built-in TUI slash commands.
pub(crate) fn builtin_specs() -> Vec<SlashCommandSpec> {
    vec![
        spec("new", "/new", "Start a fresh session", false, "Session"),
        spec(
            "resume",
            "/resume [id]",
            "Open session picker or resume by ID",
            false,
            "Session",
        ),
        spec(
            "fork",
            "/fork",
            "Fork current session into a new branch",
            false,
            "Session",
        ),
        spec(
            "model",
            "/model",
            "Switch active session or global default model",
            false,
            "Config",
        ),
        spec(
            "theme",
            "/theme",
            "Toggle Grok Night (dark) / Grok Day (light)",
            false,
            "View",
        ),
        spec(
            "tools",
            "/tools",
            "Cycle tool card density (Compact / Detailed / Minimal)",
            false,
            "View",
        ),
        spec(
            "thinking",
            "/thinking",
            "Cycle thinking visibility (Collapsed / Expanded / Hidden)",
            false,
            "View",
        ),
        spec(
            "settings",
            "/settings",
            "Open view & interaction settings (F2)",
            false,
            "View",
        ),
        spec(
            "copy",
            "/copy",
            "Copy the latest assistant response to clipboard",
            false,
            "Transcript",
        ),
        spec(
            "clear",
            "/clear",
            "Clear local transcript viewport (keeps session)",
            false,
            "Transcript",
        ),
        spec(
            "help",
            "/help",
            "Show keyboard shortcuts and commands",
            false,
            "Help",
        ),
        spec("quit", "/quit", "Exit astrcode TUI", false, "Session"),
    ]
}

fn spec(
    name: &str,
    usage: &str,
    description: &str,
    needs_argument: bool,
    category: &'static str,
) -> SlashCommandSpec {
    SlashCommandSpec {
        name: name.to_string(),
        usage: usage.to_string(),
        description: description.to_string(),
        needs_argument,
        category,
    }
}

/// Combines built-in commands with runtime/extension commands (deduplicated by name)
/// and filters by query against command name or description.
pub(crate) fn filter_commands(
    query: &str,
    extension_commands: &[SlashCommandSpec],
) -> Vec<SlashCommandSpec> {
    let mut seen = HashSet::new();
    let mut all = Vec::new();

    for cmd in builtin_specs() {
        if seen.insert(cmd.name.clone()) {
            all.push(cmd);
        }
    }
    for cmd in extension_commands {
        if seen.insert(cmd.name.clone()) {
            all.push(cmd.clone());
        }
    }

    let needle = query.trim().trim_start_matches('/').to_ascii_lowercase();
    if needle.is_empty() {
        return all;
    }

    let mut prefix = Vec::new();
    let mut fuzzy = Vec::new();
    for cmd in all {
        let name_lower = cmd.name.to_ascii_lowercase();
        let desc_lower = cmd.description.to_ascii_lowercase();
        if name_lower.starts_with(&needle) {
            prefix.push(cmd);
        } else if name_lower.contains(&needle) || desc_lower.contains(&needle) {
            fuzzy.push(cmd);
        }
    }
    prefix.extend(fuzzy);
    prefix
}

/// Formats the composer insertion text when completing a slash command via `Tab`.
pub(crate) fn completion_line(spec: &SlashCommandSpec) -> String {
    if spec.needs_argument {
        format!("/{} ", spec.name)
    } else {
        format!("/{}", spec.name)
    }
}

/// Parses raw composer text into a `SlashCommand` if it begins with `/` and matches
/// either a built-in command or a known runtime/extension command.
pub(crate) fn parse_slash(input: &str, extension_names: &HashSet<String>) -> Option<SlashCommand> {
    let trimmed = input.trim();
    let without_slash = trimmed.strip_prefix('/')?;
    if without_slash.is_empty() {
        return None;
    }

    let (cmd, rest) = match without_slash.split_once(char::is_whitespace) {
        Some((c, r)) => (c, r.trim()),
        None => (without_slash, ""),
    };

    match cmd {
        "new" => Some(SlashCommand::New),
        "resume" => Some(SlashCommand::Resume(rest.to_string())),
        "fork" => Some(SlashCommand::Fork),
        "model" => Some(SlashCommand::Model),
        "theme" => Some(SlashCommand::Theme),
        "tools" => Some(SlashCommand::Tools),
        "thinking" => Some(SlashCommand::Thinking),
        "settings" => Some(SlashCommand::Settings),
        "clear" => Some(SlashCommand::Clear),
        "copy" => Some(SlashCommand::Copy),
        "help" => Some(SlashCommand::Help),
        "quit" | "exit" => Some(SlashCommand::Quit),
        other if extension_names.contains(other) => Some(SlashCommand::Extension {
            name: other.to_string(),
            arguments: rest.to_string(),
        }),
        _ => None,
    }
}

/// Looks up an extension keybinding matching a normalized key identifier (e.g. `"shift+tab"`).
pub(crate) fn find_keybinding<'a>(
    bindings: &'a [RegisteredKeybinding],
    key_id: &str,
) -> Option<(&'a str, &'a str)> {
    let target = key_id.trim().to_ascii_lowercase();
    bindings.iter().find_map(|kb| {
        if kb.key.trim().to_ascii_lowercase() == target {
            Some((kb.command.as_str(), kb.arguments.as_str()))
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_builtins_and_extension_commands() {
        let mut ext = HashSet::new();
        ext.insert("compact".to_string());
        ext.insert("recap".to_string());

        assert_eq!(parse_slash("/new", &ext), Some(SlashCommand::New));
        assert_eq!(
            parse_slash("/resume abc-123", &ext),
            Some(SlashCommand::Resume("abc-123".into()))
        );
        assert_eq!(parse_slash("/fork", &ext), Some(SlashCommand::Fork));
        assert_eq!(parse_slash("/theme", &ext), Some(SlashCommand::Theme));
        assert_eq!(parse_slash("/exit", &ext), Some(SlashCommand::Quit));
        assert_eq!(
            parse_slash("/compact focus on tests", &ext),
            Some(SlashCommand::Extension {
                name: "compact".into(),
                arguments: "focus on tests".into(),
            })
        );
        assert_eq!(parse_slash("/unknown", &ext), None);
        assert_eq!(parse_slash("plain prompt", &ext), None);
    }

    #[test]
    fn filter_prioritizes_prefix_matches_and_deduplicates() {
        let ext = vec![
            spec("compact", "/compact", "Compact context", false, "Runtime"),
            spec(
                "model",
                "/model",
                "Duplicate should be skipped",
                false,
                "Runtime",
            ),
        ];
        let results = filter_commands("mo", &ext);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "model");
        assert_eq!(results[0].category, "Config");
    }

    #[test]
    fn keybinding_lookup_is_case_insensitive() {
        let bindings = vec![RegisteredKeybinding {
            key: "Shift+Tab".into(),
            command: "mode".into(),
            arguments: "next".into(),
        }];
        assert_eq!(
            find_keybinding(&bindings, "shift+tab"),
            Some(("mode", "next"))
        );
    }
}
