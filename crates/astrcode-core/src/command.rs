//! Shared slash-command naming primitives.

/// Normalize a slash-command name by trimming whitespace, stripping leading `/`,
/// and lowercasing ASCII letters.
pub fn normalize_slash_command_name(name: &str) -> String {
    name.trim().trim_start_matches('/').to_ascii_lowercase()
}
