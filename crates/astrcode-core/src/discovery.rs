//! Per-directory caching for extension-side discovery results.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Mutex,
};

/// Origin of a layered `.claude/<subdir>` / `.astrcode/<subdir>` discovery directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigDirOrigin {
    UserClaude,
    UserAstrcode,
    ProjectClaude,
    ProjectAstrcode,
}

/// Returns layered configuration directories in ascending override priority:
/// 1. User-level: `<home>/.claude/<subdir>`, `<home>/.astrcode/<subdir>`
/// 2. Project-level: for each ancestor of `working_dir` from filesystem root down to `working_dir`,
///    `<ancestor>/.claude/<subdir>` then `<ancestor>/.astrcode/<subdir>`, skipping any directory
///    already visited at user level.
pub fn layered_config_dirs(
    subdir: &str,
    working_dir: Option<&Path>,
    home_dir: Option<&Path>,
) -> Vec<(PathBuf, ConfigDirOrigin)> {
    let mut dirs = Vec::new();
    let user_dirs = home_dir.map(|home| {
        [
            (
                home.join(".claude").join(subdir),
                ConfigDirOrigin::UserClaude,
            ),
            (
                home.join(".astrcode").join(subdir),
                ConfigDirOrigin::UserAstrcode,
            ),
        ]
    });

    if let Some(ref user) = user_dirs {
        dirs.extend(user.iter().cloned());
    }
    let user_keys = user_dirs
        .as_ref()
        .map(|user| [dir_dedup_key(&user[0].0), dir_dedup_key(&user[1].0)]);

    if let Some(wd) = working_dir {
        let mut ancestors: Vec<&Path> = wd.ancestors().collect();
        ancestors.reverse();
        for ancestor in ancestors {
            for (dir, origin) in [
                (
                    ancestor.join(".claude").join(subdir),
                    ConfigDirOrigin::ProjectClaude,
                ),
                (
                    ancestor.join(".astrcode").join(subdir),
                    ConfigDirOrigin::ProjectAstrcode,
                ),
            ] {
                let key = dir_dedup_key(&dir);
                if user_keys
                    .as_ref()
                    .is_some_and(|keys| keys.iter().any(|u| u == &key))
                {
                    continue;
                }
                dirs.push((dir, origin));
            }
        }
    }

    dirs
}

fn dir_dedup_key(path: &Path) -> PathBuf {
    let normalized = crate::hostpaths::normalize_lexical_path(path);
    let raw = normalized.to_string_lossy();
    let stripped = crate::config::defaults::strip_windows_verbatim_prefix(&raw);
    #[cfg(windows)]
    {
        PathBuf::from(stripped.to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(stripped)
    }
}

/// Caches discovery results (skills, agents, ...) keyed by working directory so
/// repeated tool calls do not rescan the filesystem.
///
/// Poisoned locks are recovered rather than propagated: a panic while another
/// thread held the lock must not permanently wedge the cache.
pub struct DiscoveryCache<V> {
    entries: Mutex<HashMap<String, V>>,
}

impl<V> DiscoveryCache<V> {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl<V> Default for DiscoveryCache<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V: Clone> DiscoveryCache<V> {
    /// Return the cached value for `key`, running `discover` and caching its
    /// result on a miss. The lock is not held while `discover` runs, so
    /// concurrent misses may discover more than once; each caller keeps its own
    /// result and the first inserted value stays cached.
    pub fn get_or_discover(&self, key: &str, discover: impl FnOnce() -> V) -> V {
        if let Some(value) = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
        {
            return value.clone();
        }
        let value = discover();
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_string())
            .or_insert_with(|| value.clone());
        value
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn caches_per_key_and_discovers_once_per_key() {
        let cache = DiscoveryCache::<Vec<String>>::new();
        let calls = AtomicUsize::new(0);

        let first = cache.get_or_discover("/a", || {
            calls.fetch_add(1, Ordering::SeqCst);
            vec!["one".to_string()]
        });
        let second = cache.get_or_discover("/a", || {
            calls.fetch_add(1, Ordering::SeqCst);
            vec!["two".to_string()]
        });
        let other = cache.get_or_discover("/b", || {
            calls.fetch_add(1, Ordering::SeqCst);
            vec!["three".to_string()]
        });

        assert_eq!(first, vec!["one".to_string()]);
        assert_eq!(second, vec!["one".to_string()]);
        assert_eq!(other, vec!["three".to_string()]);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn layered_config_dirs_orders_user_then_ancestors_without_duplicates() {
        let home = Path::new("/home/dev");
        let work = Path::new("/home/dev/repo/sub");
        let dirs = layered_config_dirs("skills", Some(work), Some(home));
        assert_eq!(
            dirs[0],
            (
                home.join(".claude").join("skills"),
                ConfigDirOrigin::UserClaude
            )
        );
        assert_eq!(
            dirs[1],
            (
                home.join(".astrcode").join("skills"),
                ConfigDirOrigin::UserAstrcode
            )
        );
        let project_claude_count = dirs
            .iter()
            .filter(|(p, _)| *p == home.join(".claude").join("skills"))
            .count();
        assert_eq!(project_claude_count, 1);
        assert_eq!(
            dirs.last(),
            Some(&(
                work.join(".astrcode").join("skills"),
                ConfigDirOrigin::ProjectAstrcode
            ))
        );
    }

    #[test]
    fn layered_config_dirs_deduplicates_lexically_equivalent_user_paths() {
        let home = Path::new("/home/dev/.");
        let work = Path::new("/home/dev/repo");
        let dirs = layered_config_dirs("skills", Some(work), Some(home));
        let user_equivalent_count = dirs
            .iter()
            .filter(|(p, _)| {
                dir_dedup_key(p) == dir_dedup_key(Path::new("/home/dev/.claude/skills"))
            })
            .count();
        assert_eq!(user_equivalent_count, 1);
    }

    #[cfg(windows)]
    #[test]
    fn layered_config_dirs_deduplicates_case_and_verbatim_prefix_on_windows() {
        let home = Path::new(r"\\?\C:\Users\Dev");
        let work = Path::new(r"c:\users\dev\repo\sub");
        let dirs = layered_config_dirs("skills", Some(work), Some(home));
        let claude_matches = dirs
            .iter()
            .filter(|(p, _)| {
                dir_dedup_key(p) == dir_dedup_key(Path::new(r"C:\Users\Dev\.claude\skills"))
            })
            .count();
        assert_eq!(claude_matches, 1);
        let astrcode_matches = dirs
            .iter()
            .filter(|(p, _)| {
                dir_dedup_key(p) == dir_dedup_key(Path::new(r"C:\Users\Dev\.astrcode\skills"))
            })
            .count();
        assert_eq!(astrcode_matches, 1);
    }
}
