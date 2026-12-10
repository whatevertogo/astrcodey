use std::path::Path;

use astrcode_core::hostpaths::{
    WORKSPACE_IGNORED_DIRECTORIES, has_sensitive_path_component, is_sensitive_path_component,
};
use ignore::WalkBuilder;

use super::{WorkspaceError, normalize_rel_display};

const MAX_SCAN_ENTRIES: usize = 12_000;
const MAX_SEARCH_LIMIT: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSearchItem {
    pub path: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSearchResult {
    pub items: Vec<WorkspaceSearchItem>,
    pub truncated: bool,
}

pub(super) fn search_files_blocking(
    root: &Path,
    query: &str,
    limit: usize,
) -> Result<WorkspaceSearchResult, WorkspaceError> {
    let canon_root = root.canonicalize()?;
    let limit = limit.clamp(1, MAX_SEARCH_LIMIT);
    let needle = query.trim().to_lowercase();

    let mut builder = WalkBuilder::new(&canon_root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(true)
        .follow_links(false)
        .filter_entry(|entry| {
            let name = entry.file_name();
            if name.to_str().is_some_and(is_sensitive_path_component) {
                return false;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir())
                && name
                    .to_str()
                    .is_some_and(|s| WORKSPACE_IGNORED_DIRECTORIES.contains(&s))
            {
                return false;
            }
            true
        });

    let mut scored: Vec<(u8, usize, WorkspaceSearchItem)> = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;

    for entry_result in builder.build() {
        let Ok(entry) = entry_result else {
            continue;
        };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        scanned += 1;
        if scanned > MAX_SCAN_ENTRIES {
            truncated = true;
            break;
        }
        let Ok(rel) = entry.path().strip_prefix(&canon_root) else {
            continue;
        };
        let rel_str = normalize_rel_display(rel);
        if rel_str.is_empty() || has_sensitive_path_component(Path::new(&rel_str)) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(rank) = match_rank(&rel_str, &name, &needle) {
            scored.push((
                rank,
                rel_str.len(),
                WorkspaceSearchItem {
                    path: rel_str,
                    name,
                },
            ));
        }
    }

    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.path.cmp(&b.2.path))
    });

    if scored.len() > limit {
        truncated = true;
        scored.truncate(limit);
    }

    Ok(WorkspaceSearchResult {
        items: scored.into_iter().map(|(_, _, item)| item).collect(),
        truncated,
    })
}

fn match_rank(rel_path: &str, name: &str, needle: &str) -> Option<u8> {
    if needle.is_empty() {
        return Some(0);
    }
    let name_lower = name.to_lowercase();
    if name_lower == needle {
        return Some(0);
    }
    if name_lower.starts_with(needle) {
        return Some(1);
    }
    if name_lower.contains(needle) {
        return Some(2);
    }
    let path_lower = rel_path.to_lowercase();
    if path_lower.contains(needle) {
        return Some(3);
    }
    if is_subsequence(needle, &path_lower) {
        return Some(4);
    }
    None
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = needle.chars();
    let Some(mut target) = chars.next() else {
        return true;
    };
    for ch in haystack.chars() {
        if ch == target {
            match chars.next() {
                Some(next) => target = next,
                None => return true,
            }
        }
    }
    false
}
