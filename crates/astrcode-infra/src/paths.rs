//! Process-level directory primitives shared across the workspace.
//!
//! These functions form the lowest layer in the dependency graph so crates such as
//! desktop shell and logging can resolve AstrCode's data directory without pulling in
//! `astrcode-core`. Product-level configuration defaults continue to re-export them from
//! `astrcode_core::config::defaults`.

use std::path::{Path, PathBuf};

#[cfg(any(feature = "daemon", test))]
use sha2::{Digest, Sha256};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::trusted_tmp_launch_path;

const USER_HOME_ENV: &str = "ASTRCODE_HOME_DIR";
#[cfg(any(feature = "daemon", test))]
pub(crate) const RUNTIME_DIR_ENV: &str = "ASTRCODE_RUNTIME_DIR";
#[cfg(any(feature = "daemon", test))]
const DAEMON_SCOPE_HEX_LEN: usize = 16;

/// Returns the user home directory used by AstrCode.
///
/// Honors `ASTRCODE_HOME_DIR` when set; otherwise uses the system home directory,
/// falling back to the current directory when it cannot be resolved.
pub fn user_home_dir() -> PathBuf {
    env_path(USER_HOME_ENV)
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Returns AstrCode's process-level data directory, `~/.astrcode` by default.
pub fn astrcode_dir() -> PathBuf {
    user_home_dir().join(".astrcode")
}

/// Returns AstrCode's managed default workspace directory, `~/.astrcode/workspace` by default.
pub fn default_workspace_dir() -> PathBuf {
    astrcode_dir().join("workspace")
}

/// Returns the volatile OS runtime directory for the current process's daemon scope.
///
/// Honors `ASTRCODE_RUNTIME_DIR` when set; otherwise resolves the platform runtime base
/// directory and appends the deterministic scope ID derived from [`astrcode_dir`].
#[cfg(any(feature = "daemon", test))]
pub(crate) fn daemon_runtime_dir() -> PathBuf {
    env_path(RUNTIME_DIR_ENV).unwrap_or_else(|| daemon_runtime_dir_for(&astrcode_dir()))
}

/// Returns the volatile OS runtime directory scoped to a specific AstrCode data directory.
///
/// Volatile lock files and daemon endpoint metadata live here rather than inside `~/.astrcode`
/// so configuration backups/sync tools never see transient runtime state and separate data
/// directories never collide.
#[cfg(any(feature = "daemon", test))]
pub(crate) fn daemon_runtime_dir_for(data_dir: &Path) -> PathBuf {
    os_runtime_base_dir().join(daemon_scope_id(data_dir))
}

/// Computes a deterministic 16-hex-character scope identifier for an AstrCode data directory.
///
/// Canonicalizes the longest existing path prefix, strips Windows verbatim prefixes, normalizes
/// separators to `/`, and hashes the resulting UTF-8 path with SHA-256 so Rust and Node.js
/// tooling derive the exact same runtime directory.
#[cfg(any(feature = "daemon", test))]
pub(crate) fn daemon_scope_id(data_dir: &Path) -> String {
    let normalized = normalize_scope_path(data_dir);
    let digest = Sha256::digest(normalized.as_bytes());
    crate::encode_lower_hex(&digest)[..DAEMON_SCOPE_HEX_LEN].to_owned()
}

/// Returns the data directory for an extension below the given storage base:
/// `<base>/extension_data/<extension_id>`.
pub fn extension_data_dir(base: &Path, extension_id: &str) -> PathBuf {
    base.join("extension_data").join(extension_id)
}

#[cfg(any(feature = "daemon", test))]
fn os_runtime_base_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        dirs::data_local_dir()
            .unwrap_or_else(|| user_home_dir().join("AppData").join("Local"))
            .join("astrcode")
            .join("run")
    }
    #[cfg(target_os = "macos")]
    {
        std::env::temp_dir().join("astrcode-run")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        dirs::runtime_dir()
            .map(|dir| dir.join("astrcode"))
            .unwrap_or_else(|| {
                // SAFETY: `geteuid` has no preconditions and always returns the effective UID.
                let uid = unsafe { libc::geteuid() };
                std::env::temp_dir().join(format!("astrcode-run-{uid}"))
            })
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        std::env::temp_dir().join("astrcode-run")
    }
}

#[cfg(any(feature = "daemon", test))]
fn normalize_scope_path(path: &Path) -> String {
    let resolved = canonicalize_existing_prefix(path);
    let raw = resolved.to_string_lossy();
    let stripped = strip_windows_verbatim_prefix(&raw);
    let mut normalized = stripped.replace('\\', "/");
    while normalized.len() > 1 && normalized.ends_with('/') {
        #[cfg(target_os = "windows")]
        if normalized.len() == 3 && normalized.as_bytes()[1] == b':' {
            break;
        }
        normalized.pop();
    }
    #[cfg(target_os = "windows")]
    {
        normalized.make_ascii_lowercase();
    }
    normalized
}

#[cfg(any(feature = "daemon", test))]
fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    let absolute = if path.is_relative() {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        }
    } else {
        path.to_path_buf()
    };

    if let Ok(canonical) = std::fs::canonicalize(&absolute) {
        return canonical;
    }
    let mut current = absolute.clone();
    let mut tail = Vec::new();
    while let Some(name) = current.file_name().map(std::ffi::OsStr::to_os_string) {
        let Some(parent) = current.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        tail.push(name);
        current = parent.to_path_buf();
        if let Ok(mut canonical) = std::fs::canonicalize(&current) {
            for component in tail.into_iter().rev() {
                canonical.push(component);
            }
            return canonical;
        }
    }
    absolute
}

/// Strips Windows verbatim path prefixes (`\\?\UNC\` → `\\`, `\\?\` → stripped).
pub fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.to_owned()
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, OnceLock};

    use super::*;

    #[test]
    fn application_directories_follow_home_dir_override() {
        let _guard = env_lock().lock().unwrap();
        let previous = std::env::var_os(USER_HOME_ENV);
        // SAFETY: tests accessing this variable serialize through `env_lock`.
        unsafe { std::env::set_var(USER_HOME_ENV, "/tmp/astrcode-paths-test") };

        assert_eq!(user_home_dir(), PathBuf::from("/tmp/astrcode-paths-test"));
        assert_eq!(
            astrcode_dir(),
            PathBuf::from("/tmp/astrcode-paths-test/.astrcode")
        );

        match previous {
            // SAFETY: tests accessing this variable serialize through `env_lock`.
            Some(value) => unsafe { std::env::set_var(USER_HOME_ENV, value) },
            // SAFETY: tests accessing this variable serialize through `env_lock`.
            None => unsafe { std::env::remove_var(USER_HOME_ENV) },
        }
    }

    #[test]
    fn daemon_runtime_dir_scopes_by_data_dir_and_honors_env_override() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let scope_a1 = daemon_scope_id(dir_a.path());
        let scope_a2 = daemon_scope_id(&dir_a.path().join("."));
        let scope_b = daemon_scope_id(dir_b.path());
        assert_eq!(scope_a1.len(), DAEMON_SCOPE_HEX_LEN);
        assert_eq!(scope_a1, scope_a2);
        assert_ne!(scope_a1, scope_b);
        assert_ne!(
            daemon_runtime_dir_for(dir_a.path()),
            daemon_runtime_dir_for(dir_b.path())
        );

        let _guard = env_lock().lock().unwrap();
        let previous = std::env::var_os(RUNTIME_DIR_ENV);
        // SAFETY: tests accessing this variable serialize through `env_lock`.
        unsafe { std::env::set_var(RUNTIME_DIR_ENV, dir_a.path()) };
        assert_eq!(daemon_runtime_dir(), dir_a.path());
        match previous {
            // SAFETY: tests accessing this variable serialize through `env_lock`.
            Some(value) => unsafe { std::env::set_var(RUNTIME_DIR_ENV, value) },
            // SAFETY: tests accessing this variable serialize through `env_lock`.
            None => unsafe { std::env::remove_var(RUNTIME_DIR_ENV) },
        }
    }

    #[test]
    fn daemon_scope_id_matches_for_relative_and_absolute_nonexistent_paths() {
        let cwd = std::env::current_dir().unwrap();
        let relative = Path::new("nonexistent-astrcode-scope-probe").join(".astrcode");
        let absolute = cwd.join(&relative);
        assert_eq!(daemon_scope_id(&relative), daemon_scope_id(&absolute));

        let single_segment = Path::new("nonexistent-astrcode-single-segment");
        assert_eq!(
            daemon_scope_id(single_segment),
            daemon_scope_id(&cwd.join(single_segment))
        );
    }

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }
}
