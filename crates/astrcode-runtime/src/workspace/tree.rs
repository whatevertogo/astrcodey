use std::path::Path;

use astrcode_core::hostpaths::{
    WORKSPACE_IGNORED_DIRECTORIES, has_sensitive_path_component, is_sensitive_path_component,
};

use super::{WorkspaceError, normalize_rel_display, resolve_existing_workspace_path};

const MAX_TREE_DEPTH: usize = 4;
const MAX_TREE_ENTRIES: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceTreeEntryKind {
    Directory,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceTreeEntry {
    pub name: String,
    pub path: String,
    pub kind: WorkspaceTreeEntryKind,
    pub size: Option<u64>,
    pub has_children: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceTreeListing {
    pub path: String,
    pub entries: Vec<WorkspaceTreeEntry>,
    pub truncated: bool,
}

pub(super) fn list_tree_blocking(
    root: &Path,
    relative_path: Option<&str>,
    depth: usize,
    include_ignored: bool,
) -> Result<WorkspaceTreeListing, WorkspaceError> {
    let canon_root = root.canonicalize()?;
    let (target_dir, display_rel) = match relative_path
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ".")
    {
        Some(rel) => resolve_existing_workspace_path(&canon_root, rel)?,
        None => (canon_root.clone(), String::new()),
    };

    let meta = std::fs::metadata(&target_dir)?;
    if !meta.is_dir() {
        return Err(WorkspaceError::NotADirectory(display_rel));
    }

    let max_depth = depth.clamp(1, MAX_TREE_DEPTH);
    let mut entries = Vec::new();
    let mut truncated = false;
    collect_dir_entries(
        &canon_root,
        &target_dir,
        1,
        max_depth,
        include_ignored,
        &mut entries,
        &mut truncated,
    )?;

    Ok(WorkspaceTreeListing {
        path: display_rel,
        entries,
        truncated,
    })
}

fn collect_dir_entries(
    canon_root: &Path,
    dir: &Path,
    current_depth: usize,
    max_depth: usize,
    include_ignored: bool,
    out: &mut Vec<WorkspaceTreeEntry>,
    truncated: &mut bool,
) -> Result<(), WorkspaceError> {
    let mut children = Vec::new();
    for entry_result in std::fs::read_dir(dir)? {
        let Ok(entry) = entry_result else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_sensitive_path_component(&name) {
            continue;
        }
        if !include_ignored && WORKSPACE_IGNORED_DIRECTORIES.contains(&name.as_str()) {
            continue;
        }
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let is_dir = if file_type.is_dir() {
            true
        } else if file_type.is_symlink() {
            let Ok(target) = path.canonicalize() else {
                continue;
            };
            if !target.starts_with(canon_root) {
                continue;
            }
            target.is_dir()
        } else {
            false
        };
        let Ok(rel) = path.strip_prefix(canon_root) else {
            continue;
        };
        let rel_str = normalize_rel_display(rel);
        if has_sensitive_path_component(Path::new(&rel_str)) {
            continue;
        }
        let size = if is_dir {
            None
        } else {
            entry.metadata().ok().map(|m| m.len())
        };
        let has_children = is_dir
            && std::fs::read_dir(&path)
                .ok()
                .and_then(|mut it| it.next())
                .is_some();
        children.push((
            path,
            WorkspaceTreeEntry {
                name,
                path: rel_str,
                kind: if is_dir {
                    WorkspaceTreeEntryKind::Directory
                } else {
                    WorkspaceTreeEntryKind::File
                },
                size,
                has_children,
            },
        ));
    }

    children.sort_by(|(_, a), (_, b)| {
        let kind_rank = |k: WorkspaceTreeEntryKind| match k {
            WorkspaceTreeEntryKind::Directory => 0u8,
            WorkspaceTreeEntryKind::File => 1u8,
        };
        kind_rank(a.kind)
            .cmp(&kind_rank(b.kind))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });

    for (abs_path, item) in children {
        if out.len() >= MAX_TREE_ENTRIES {
            *truncated = true;
            return Ok(());
        }
        let is_dir = item.kind == WorkspaceTreeEntryKind::Directory;
        out.push(item);
        if is_dir && current_depth < max_depth {
            collect_dir_entries(
                canon_root,
                &abs_path,
                current_depth + 1,
                max_depth,
                include_ignored,
                out,
                truncated,
            )?;
            if *truncated {
                return Ok(());
            }
        }
    }

    Ok(())
}
