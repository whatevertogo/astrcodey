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

fn validate_symlink_target(canon_root: &Path, target: &Path, include_ignored: bool) -> bool {
    let Ok(target_rel) = target.strip_prefix(canon_root) else {
        return false;
    };
    let target_rel_str = normalize_rel_display(target_rel);
    if target_rel_str.is_empty() || has_sensitive_path_component(Path::new(&target_rel_str)) {
        return false;
    }
    if !include_ignored
        && target_rel.components().any(|component| {
            component
                .as_os_str()
                .to_str()
                .is_some_and(|s| WORKSPACE_IGNORED_DIRECTORIES.contains(&s))
        })
    {
        return false;
    }
    true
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
        let (is_dir, symlink_target) = if file_type.is_dir() {
            (true, None)
        } else if file_type.is_symlink() {
            let Ok(target) = path.canonicalize() else {
                continue;
            };
            if !validate_symlink_target(canon_root, &target, include_ignored) {
                continue;
            }
            (target.is_dir(), Some(target))
        } else {
            (false, None)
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
        } else if let Some(target) = &symlink_target {
            std::fs::metadata(target).ok().map(|m| m.len())
        } else {
            entry.metadata().ok().map(|m| m.len())
        };
        let dir_to_probe = symlink_target.as_deref().unwrap_or(&path);
        let has_children = is_dir
            && std::fs::read_dir(dir_to_probe)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_symlink_target_rejects_sensitive_outside_and_ignored_targets() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let outside = temp.path().join("outside.txt");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(&outside, "outside").unwrap();
        std::fs::write(root.join(".env"), "SECRET=1").unwrap();
        std::fs::write(root.join(".git/config"), "[core]").unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("target/build.rs"), "// build").unwrap();

        let canon_root = root.canonicalize().unwrap();
        assert!(!validate_symlink_target(
            &canon_root,
            &outside.canonicalize().unwrap(),
            false
        ));
        assert!(!validate_symlink_target(&canon_root, &canon_root, false));
        assert!(!validate_symlink_target(
            &canon_root,
            &root.join(".env").canonicalize().unwrap(),
            false
        ));
        assert!(!validate_symlink_target(
            &canon_root,
            &root.join(".git/config").canonicalize().unwrap(),
            true
        ));
        assert!(!validate_symlink_target(
            &canon_root,
            &root.join("target/build.rs").canonicalize().unwrap(),
            false
        ));
        assert!(validate_symlink_target(
            &canon_root,
            &root.join("target/build.rs").canonicalize().unwrap(),
            true
        ));
        assert!(validate_symlink_target(
            &canon_root,
            &root.join("src/main.rs").canonicalize().unwrap(),
            false
        ));
    }

    #[test]
    fn list_tree_hides_symlinks_pointing_to_sensitive_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".env"), "SECRET=1").unwrap();
        std::fs::write(root.join(".git/config"), "[core]").unwrap();
        std::fs::write(root.join("visible.txt"), "hello").unwrap();

        let env_link = root.join("innocent_env.txt");
        let git_link = root.join("innocent_git");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(root.join(".env"), &env_link).is_ok()
            && std::os::unix::fs::symlink(root.join(".git"), &git_link).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(root.join(".env"), &env_link).is_ok()
            && std::os::windows::fs::symlink_dir(root.join(".git"), &git_link).is_ok();
        if !linked {
            return;
        }

        let listing = list_tree_blocking(&root, None, 2, true).unwrap();
        let names: Vec<&str> = listing.entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"visible.txt"));
        assert!(!names.contains(&"innocent_env.txt"));
        assert!(!names.contains(&"innocent_git"));
    }
}
