use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use astrcode_core::{
    config::defaults::astrcode_dir, hostpaths::read_bounded_file_prefix, types::utf8_prefix,
};

use super::PromptFiles;

const MAX_IDENTITY_SIZE: usize = 8192;
const MAX_RULE_FILE_BYTES: usize = 256 * 1024;
const MAX_NESTED_RULE_FILE_BYTES: usize = 16_384;
/// Priority order for repository instruction files inside a single directory.
const RULE_FILE_CANDIDATES: &[&str] = &["AGENTS.md", "CLAUDE.md"];

/// A single instruction file discovered dynamically inside a workspace subdirectory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredRuleFile {
    pub canonical_path: PathBuf,
    pub display_path: String,
    pub content: String,
}

pub async fn load_prompt_files(working_dir: &str, include_agents_rules: bool) -> PromptFiles {
    let working_dir = PathBuf::from(working_dir);
    let fallback_dir = working_dir.clone();
    tokio::task::spawn_blocking(move || read_prompt_files(&working_dir, include_agents_rules))
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(error = %error, "prompt file preload task failed; reading inline");
            read_prompt_files(&fallback_dir, include_agents_rules)
        })
}

pub(super) fn read_prompt_files(working_dir: &Path, include_agents_rules: bool) -> PromptFiles {
    let (project_rules, loaded_rule_paths) = if include_agents_rules {
        load_project_rules(working_dir)
    } else {
        (None, Vec::new())
    };
    PromptFiles {
        identity: load_identity(&astrcode_dir().join("IDENTITY.md")),
        user_rules: if include_agents_rules {
            load_user_rules(&astrcode_dir())
        } else {
            None
        },
        project_rules,
        loaded_rule_paths,
    }
}

/// Discovers nested `AGENTS.md` / `CLAUDE.md` instruction files strictly below `working_dir`
/// along the directory chain leading to `touched_path` (parent-to-child order).
///
/// Ancestors up to and including `working_dir` are intentionally excluded because they are
/// already loaded into the frozen `[Project Rules]` section of the system prompt.
pub fn discover_nested_rule_files(
    working_dir: &Path,
    touched_path: &Path,
) -> Vec<DiscoveredRuleFile> {
    let Ok(canonical_root) = fs::canonicalize(working_dir) else {
        return Vec::new();
    };
    let resolved = if touched_path.is_absolute() {
        touched_path.to_path_buf()
    } else {
        working_dir.join(touched_path)
    };
    let target_dir = if resolved.is_dir() {
        resolved
    } else {
        match resolved.parent() {
            Some(parent) => parent.to_path_buf(),
            None => return Vec::new(),
        }
    };
    let Ok(canonical_target_dir) = fs::canonicalize(&target_dir) else {
        return Vec::new();
    };
    let Ok(rel_dir) = canonical_target_dir.strip_prefix(&canonical_root) else {
        return Vec::new();
    };
    if rel_dir.as_os_str().is_empty() {
        return Vec::new();
    }

    let mut current = canonical_root.clone();
    let mut deduper = RuleFileDeduper::default();
    let mut discovered = Vec::new();

    for component in rel_dir.components() {
        current.push(component);
        let Some(candidate) = find_rule_file_in_dir(&current) else {
            continue;
        };
        let Some((canonical_file, raw)) = deduper.read_unique(&candidate) else {
            continue;
        };
        let content = utf8_prefix(raw.trim(), MAX_NESTED_RULE_FILE_BYTES).to_owned();
        let display_path = canonical_file
            .strip_prefix(&canonical_root)
            .unwrap_or(&canonical_file)
            .to_string_lossy()
            .replace('\\', "/");
        discovered.push(DiscoveredRuleFile {
            canonical_path: canonical_file,
            display_path,
            content,
        });
    }
    discovered
}

#[derive(Default)]
struct RuleFileDeduper {
    seen_paths: HashSet<PathBuf>,
    seen_contents: HashSet<String>,
}

fn read_bounded_utf8(path: &Path, max_bytes: usize) -> Option<String> {
    let prefix = read_bounded_file_prefix(path, max_bytes).ok()?;
    let raw = String::from_utf8_lossy(&prefix.bytes);
    Some(utf8_prefix(&raw, max_bytes).to_owned())
}

impl RuleFileDeduper {
    fn read_unique(&mut self, candidate: &Path) -> Option<(PathBuf, String)> {
        let canonical = fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
        if !self.seen_paths.insert(canonical.clone()) {
            return None;
        }
        let raw = read_bounded_utf8(&canonical, MAX_RULE_FILE_BYTES)?;
        let trimmed = raw.trim();
        if trimmed.is_empty() || !self.seen_contents.insert(trimmed.to_owned()) {
            return None;
        }
        Some((canonical, raw))
    }
}

fn find_rule_file_in_dir(dir: &Path) -> Option<PathBuf> {
    RULE_FILE_CANDIDATES
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
}

fn load_identity(path: &Path) -> Option<String> {
    let content = read_bounded_utf8(path, MAX_IDENTITY_SIZE)?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }

    Some(trimmed.to_owned())
}

fn load_user_rules(user_dir: &Path) -> Option<String> {
    let path = find_rule_file_in_dir(user_dir)?;
    let content = read_bounded_utf8(&path, MAX_RULE_FILE_BYTES)?;
    let content = content.trim();
    if content.is_empty() {
        return None;
    }

    Some(format!(
        "User-wide instructions from {}:\n{}",
        path.display(),
        content
    ))
}

fn load_project_rules(working_dir: &Path) -> (Option<String>, Vec<PathBuf>) {
    let mut files = working_dir
        .ancestors()
        .filter_map(find_rule_file_in_dir)
        .collect::<Vec<_>>();
    files.reverse();
    if files.is_empty() {
        return (None, Vec::new());
    }

    let mut deduper = RuleFileDeduper::default();
    let mut loaded_paths = Vec::new();
    let mut sections = Vec::new();

    for path in files {
        let Some((canonical, text)) = deduper.read_unique(&path) else {
            continue;
        };
        loaded_paths.push(canonical);
        sections.push((path, text));
    }

    if sections.is_empty() {
        return (None, Vec::new());
    }

    let mut content = String::from(
        "The following instructions come from project rule files (AGENTS.md / CLAUDE.md). Follow \
         them; when rules conflict, deeper directories take precedence.\n",
    );
    for (path, text) in sections {
        content.push_str("\n--- ");
        content.push_str(&path.display().to_string());
        content.push_str(" ---\n");
        content.push_str(&text);
        if !text.ends_with('\n') {
            content.push('\n');
        }
    }
    (Some(content), loaded_paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_agents_md_over_claude_md_and_falls_back_to_claude_md() {
        let dir = tempfile::tempdir().expect("tempdir");
        let child = dir.path().join("pkg");
        fs::create_dir_all(&child).expect("mkdir pkg");
        fs::write(dir.path().join("AGENTS.md"), "root agents rule\n").expect("root agents");
        fs::write(dir.path().join("CLAUDE.md"), "root claude ignored\n").expect("root claude");
        fs::write(child.join("CLAUDE.md"), "pkg claude rule\n").expect("pkg claude");

        let (rules, loaded) = load_project_rules(&child);
        let rules = rules.expect("rules loaded");
        assert!(rules.contains("project rule files (AGENTS.md / CLAUDE.md)"));
        assert!(rules.contains("deeper directories take precedence"));
        assert!(rules.contains("root agents rule"));
        assert!(!rules.contains("root claude ignored"));
        assert!(rules.contains("pkg claude rule"));
        assert_eq!(loaded.len(), 2);
    }

    #[test]
    fn discover_nested_rule_files_walks_strictly_below_working_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deep = dir.path().join("crates/sub/src");
        fs::create_dir_all(&deep).expect("mkdir deep");
        fs::write(dir.path().join("AGENTS.md"), "root rule\n").expect("root rule");
        fs::write(dir.path().join("crates/CLAUDE.md"), "crates claude rule\n")
            .expect("crates rule");
        fs::write(dir.path().join("crates/sub/AGENTS.md"), "sub agents rule\n").expect("sub rule");
        let file = deep.join("lib.rs");
        fs::write(&file, "pub fn demo() {}\n").expect("write lib.rs");

        let found = discover_nested_rule_files(dir.path(), Path::new("crates/sub/src/lib.rs"));
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].display_path, "crates/CLAUDE.md");
        assert!(found[0].content.contains("crates claude rule"));
        assert_eq!(found[1].display_path, "crates/sub/AGENTS.md");
        assert!(found[1].content.contains("sub agents rule"));
    }
}
