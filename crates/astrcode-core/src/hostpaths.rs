//! Host path operations exposed to extensions.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read as _, Write as _},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Serialize, de::DeserializeOwned};

pub use crate::config::defaults::{astrcode_dir, user_home_dir};

/// Default VCS and build directories excluded from workspace tree and file search views.
pub const WORKSPACE_IGNORED_DIRECTORIES: &[&str] = &[
    ".git",
    ".svn",
    ".hg",
    ".bzr",
    ".jj",
    ".sl",
    "node_modules",
    "target",
    "__pycache__",
    ".gradle",
    ".dart_tool",
    "Pods",
    ".swiftbuild",
];

/// Errors produced when validating or canonicalizing a relative path inside a workspace root.
#[derive(Debug, thiserror::Error)]
pub enum WorkspacePathError {
    #[error("empty path")]
    EmptyPath,
    #[error("path contains NUL")]
    ContainsNul,
    #[error("absolute paths are not allowed")]
    AbsolutePathNotAllowed,
    #[error("path escapes workspace root")]
    EscapesWorkspaceRoot,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Validate a relative workspace path's components: rejects empty paths, absolute components,
/// and parent-directory (`..`) traversal.
pub fn validate_relative_path_components(relative: &Path) -> Result<(), WorkspacePathError> {
    if relative.as_os_str().is_empty() {
        return Err(WorkspacePathError::EmptyPath);
    }
    for component in relative.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                return Err(WorkspacePathError::AbsolutePathNotAllowed);
            },
            Component::ParentDir => {
                return Err(WorkspacePathError::EscapesWorkspaceRoot);
            },
            Component::CurDir | Component::Normal(_) => {},
        }
    }
    Ok(())
}

/// Canonicalize an existing relative path under `root`, rejecting traversal and symlink escapes.
pub fn canonicalize_workspace_path(
    root: impl AsRef<Path>,
    relative: &str,
) -> Result<PathBuf, WorkspacePathError> {
    if relative.contains('\0') {
        return Err(WorkspacePathError::ContainsNul);
    }
    let relative = Path::new(relative);
    if relative.is_absolute() {
        return Err(WorkspacePathError::AbsolutePathNotAllowed);
    }
    validate_relative_path_components(relative)?;

    let root = root.as_ref().canonicalize()?;
    let path = root.join(relative).canonicalize()?;
    if !path.starts_with(&root) {
        return Err(WorkspacePathError::EscapesWorkspaceRoot);
    }
    Ok(path)
}

/// Bounded file prefix read result that never buffers more than `max_bytes + 1` bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedFilePrefix {
    pub bytes: Vec<u8>,
    pub total_bytes: u64,
    pub truncated: bool,
}

/// Open an existing regular file for reading without following a final symlink on Unix.
pub fn open_file_no_follow(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// Read up to `max_bytes` from `path`; returns `Ok(None)` when the file exceeds `max_bytes`.
pub fn read_bounded_file(path: &Path, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    let file = open_file_no_follow(path)?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() <= max_bytes).then_some(bytes))
}

/// Read at most `max_bytes` bytes from `path` along with its metadata byte length and truncation
/// flag, avoiding unbounded memory allocation on large files.
pub fn read_bounded_file_prefix(path: &Path, max_bytes: usize) -> io::Result<BoundedFilePrefix> {
    let file = open_file_no_follow(path)?;
    let meta_len = file.metadata()?.len();
    let mut bytes = Vec::with_capacity(meta_len.min(max_bytes as u64) as usize);
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    let truncated = bytes.len() > max_bytes;
    if truncated {
        bytes.truncate(max_bytes);
    }
    let total_bytes = meta_len.max(bytes.len() as u64);
    Ok(BoundedFilePrefix {
        bytes,
        total_bytes,
        truncated,
    })
}

/// Resolve `path` against `base_dir` unless it is already absolute.
pub fn resolve_path(base_dir: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base_dir.join(path)
    }
}

/// Atomically write `content` to `path`.
///
/// The bytes go to a unique sibling temporary file first, which is flushed and
/// synced before being renamed over `path`. Parent directories are created as needed.
pub fn write_file_atomic(path: &Path, content: &str) -> io::Result<()> {
    write_file_atomic_bytes(path, content.as_bytes())
}

#[doc(hidden)]
pub fn write_file_atomic_bytes(path: &Path, content: &[u8]) -> io::Result<()> {
    write_file_atomic_bytes_with_mode(path, content, None)
}

/// Atomically replace `path` with `content` (`write -> flush -> sync_all -> rename -> dir sync`),
/// optionally applying a Unix permission mode (`0o600`, etc.) to the temporary file before commit.
#[doc(hidden)]
pub fn write_file_atomic_bytes_with_mode(
    path: &Path,
    content: &[u8],
    unix_mode: Option<u32>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_created = !parent.exists();
    std::fs::create_dir_all(parent)?;
    if parent_created {
        sync_directory(parent.parent().filter(|p| !p.as_os_str().is_empty()))?;
    }
    let (mut temporary, temporary_path) = create_atomic_write_file(parent, unix_mode)?;
    let write_result = temporary
        .write_all(content)
        .and_then(|()| temporary.flush())
        .and_then(|()| temporary.sync_all());
    drop(temporary);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temporary_path);
        return Err(error);
    }
    if let Err(error) = replace_file(&temporary_path, path) {
        let _ = std::fs::remove_file(temporary_path);
        return Err(error);
    }
    sync_directory(Some(parent))
}

#[cfg(unix)]
#[doc(hidden)]
pub fn sync_directory(directory: Option<&Path>) -> io::Result<()> {
    if let Some(directory) = directory.filter(|d| !d.as_os_str().is_empty()) {
        File::open(directory)?.sync_all()?;
    }
    Ok(())
}

#[cfg(not(unix))]
#[doc(hidden)]
pub fn sync_directory(_directory: Option<&Path>) -> io::Result<()> {
    Ok(())
}

#[cfg(not(windows))]
fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    std::fs::rename(source, destination)
}

#[cfg(windows)]
fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;

    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    // Windows MoveFileExW can report transient ERROR_ACCESS_DENIED (5) or
    // ERROR_SHARING_VIOLATION (32) under concurrent replacements on the same target path.
    const MAX_ATTEMPTS: usize = 20;
    const ERROR_SHARING_VIOLATION: i32 = 32;

    let source = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let destination = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();

    for attempt in 0..MAX_ATTEMPTS {
        // SAFETY: both paths are owned, NUL-terminated UTF-16 buffers that remain alive for the
        // call.
        let replaced = unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if replaced != 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        let retryable = error.kind() == io::ErrorKind::PermissionDenied
            || error.raw_os_error() == Some(ERROR_SHARING_VIOLATION);
        if attempt + 1 < MAX_ATTEMPTS && retryable {
            std::thread::sleep(std::time::Duration::from_millis(
                (attempt as u64 + 1).min(10),
            ));
            continue;
        }
        return Err(error);
    }
    unreachable!("loop always returns on the final attempt")
}

static NEXT_ATOMIC_WRITE_ID: AtomicU64 = AtomicU64::new(0);

fn create_atomic_write_file(parent: &Path, unix_mode: Option<u32>) -> io::Result<(File, PathBuf)> {
    #[cfg(not(unix))]
    let _ = unix_mode;

    for _ in 0..100 {
        let id = NEXT_ATOMIC_WRITE_ID.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".astrcode-write-{}-{id}.tmp", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(mode) = unix_mode {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(mode);
        }
        match options.open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {},
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate a unique atomic-write temporary file",
    ))
}

/// Read a JSON state file; returns `Ok(None)` when the file does not exist. Parse failures are
/// returned as `io::Error`.
pub fn read_json_state<T: serde::de::DeserializeOwned>(path: &Path) -> std::io::Result<Option<T>> {
    match std::fs::read_to_string(path) {
        Ok(content) => serde_json::from_str(&content)
            .map(Some)
            .map_err(std::io::Error::other),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Atomically write a state file as pretty JSON (uses [`write_file_atomic`] internally).
pub fn write_json_state<T: serde::Serialize>(path: &Path, state: &T) -> std::io::Result<()> {
    with_state_file_lock(path, || write_json_state_unlocked(path, state))
}

/// Atomically read, update, and replace one JSON state file under its sibling lock file.
fn update_json_state<T, R>(
    path: &Path,
    update: impl FnOnce(Option<T>) -> std::io::Result<(Option<T>, R)>,
) -> std::io::Result<R>
where
    T: serde::de::DeserializeOwned + serde::Serialize,
{
    with_state_file_lock(path, || {
        let (state, result) = update(read_json_state(path)?)?;
        if let Some(state) = state {
            write_json_state_unlocked(path, &state)?;
        }
        Ok(result)
    })
}

/// Non-blocking async counterpart to [`read_json_state`].
pub async fn read_json_state_async<T>(path: impl Into<PathBuf>) -> io::Result<Option<T>>
where
    T: DeserializeOwned + Send + 'static,
{
    let path = path.into();
    tokio::task::spawn_blocking(move || read_json_state(&path))
        .await
        .map_err(|err| io::Error::other(format!("state task failed: {err}")))?
}

/// Non-blocking async counterpart to [`write_json_state`].
pub async fn write_json_state_async<T>(path: impl Into<PathBuf>, value: &T) -> io::Result<()>
where
    T: Serialize + Sync,
{
    let path = path.into();
    let json = serde_json::to_string_pretty(value).map_err(io::Error::other)?;
    tokio::task::spawn_blocking(move || {
        with_state_file_lock(&path, || write_file_atomic(&path, &json))
    })
    .await
    .map_err(|err| io::Error::other(format!("state task failed: {err}")))?
}

/// Non-blocking async counterpart to [`update_json_state`].
pub async fn update_json_state_async<T, R, F>(path: impl Into<PathBuf>, update: F) -> io::Result<R>
where
    T: Serialize + DeserializeOwned + Send + 'static,
    R: Send + 'static,
    F: FnOnce(Option<T>) -> io::Result<(Option<T>, R)> + Send + 'static,
{
    let path = path.into();
    tokio::task::spawn_blocking(move || update_json_state(&path, update))
        .await
        .map_err(|err| io::Error::other(format!("state task failed: {err}")))?
}

fn write_json_state_unlocked<T: serde::Serialize>(path: &Path, state: &T) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(state).map_err(std::io::Error::other)?;
    write_file_atomic(path, &json)
}

fn with_state_file_lock<R>(
    path: &Path,
    operation: impl FnOnce() -> io::Result<R>,
) -> io::Result<R> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "state path has no file name")
        })?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(parent.join(format!(".{file_name}.lock")))?;
    lock.lock()?;
    let result = operation();
    let unlock_result = lock.unlock();
    match (result, unlock_result) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Ok(value), Ok(())) => Ok(value),
    }
}

/// Return whether `candidate` stays inside `root`.
///
/// Existing paths are canonicalized so symlink escapes are rejected. For a path
/// that does not exist yet, lexical normalization runs first so `..` segments
/// after non-existent components cannot collapse back into `root`, and any
/// existing symlink prefix before `..` is also checked.
pub fn is_path_within(candidate: &Path, root: &Path) -> bool {
    let normalized_candidate = normalize_lexical_path(candidate);
    let Some(canon_root) = root.canonicalize().ok() else {
        let normalized_root = normalize_lexical_path(root);
        return !normalized_candidate
            .components()
            .any(|component| matches!(component, Component::ParentDir))
            && normalized_candidate.starts_with(&normalized_root);
    };

    if let Ok(canon_candidate) = candidate.canonicalize() {
        return canon_candidate.starts_with(&canon_root);
    }

    if normalized_candidate
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return false;
    }

    if candidate
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        let mut prefix = PathBuf::new();
        for component in candidate.components() {
            if matches!(component, Component::ParentDir)
                && let Ok(canon_prefix) = prefix.canonicalize()
                && !canon_prefix.starts_with(&canon_root)
            {
                return false;
            }
            prefix.push(component);
        }
    }

    nearest_existing_ancestor(&normalized_candidate)
        .and_then(|ancestor| ancestor.canonicalize().ok())
        .is_some_and(|ancestor| ancestor.starts_with(&canon_root))
}

fn nearest_existing_ancestor(path: &Path) -> Option<&Path> {
    path.ancestors().find(|ancestor| ancestor.exists())
}

/// Lexically collapse `.` and `..` without touching the filesystem.
///
/// Leading `..` on relative paths are preserved instead of silently dropped.
pub fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut components: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {},
            Component::ParentDir => match components.last() {
                Some(Component::Normal(_)) => {
                    components.pop();
                },
                Some(Component::RootDir | Component::Prefix(_)) => {},
                Some(Component::ParentDir | Component::CurDir) | None => {
                    components.push(Component::ParentDir);
                },
            },
            other => components.push(other),
        }
    }
    components.into_iter().collect()
}

/// Single source of truth for sensitive filename/directory-name matching across
/// session permission policies and workspace host routing.
pub fn is_sensitive_path_component(component: &str) -> bool {
    let name = component.to_ascii_lowercase();
    name == ".git"
        || name == ".ssh"
        || name == ".aws"
        || name == ".azure"
        || name == ".gcloud"
        || name == ".kube"
        || name == ".gitconfig"
        || name == ".npmrc"
        || name == ".pypirc"
        || name == ".netrc"
        || name == ".env"
        || name.starts_with(".env.")
        || name.starts_with("credentials")
        || name.starts_with("secret")
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
}

/// Return whether `path` (raw or lexically normalized) touches any sensitive component.
pub fn has_sensitive_path_component(path: &Path) -> bool {
    let normalized = normalize_lexical_path(path);
    path_has_raw_sensitive_component(path) || path_has_raw_sensitive_component(&normalized)
}

fn path_has_raw_sensitive_component(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::Normal(value) => value
            .to_string_lossy()
            .split(['/', '\\'])
            .any(is_sensitive_path_component),
        _ => false,
    })
}

/// Return whether a search glob/pattern explicitly references a sensitive path fragment.
pub fn pattern_explicitly_targets_sensitive_path(pattern: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    [
        ".git",
        ".ssh",
        ".aws",
        ".azure",
        ".gcloud",
        ".kube",
        ".gitconfig",
        ".npmrc",
        ".pypirc",
        ".netrc",
        ".env",
        "credential",
        "secret",
        ".pem",
        ".key",
        "id_rsa",
        "id_ed25519",
    ]
    .iter()
    .any(|sensitive| pattern.contains(sensitive))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_file_atomic_replaces_the_target_and_leaves_no_temporary_file() {
        let root = std::env::temp_dir().join(format!(
            "astrcode-sdk-hostpaths-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let path = root.join("nested").join("state.json");

        write_file_atomic(&path, "old").unwrap();
        write_file_atomic(&path, "new").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolves_paths_and_rejects_lexical_escape() {
        let root = Path::new("workspace");

        assert_eq!(
            resolve_path(root, Path::new("src/main.rs")),
            PathBuf::from("workspace/src/main.rs")
        );
        assert!(is_path_within(Path::new("workspace/src/main.rs"), root));
        assert!(!is_path_within(Path::new("workspace/../outside"), root));
        assert!(!is_path_within(Path::new("../outside"), root));
        assert_eq!(
            normalize_lexical_path(Path::new("./src/../.env")),
            PathBuf::from(".env")
        );
        assert_eq!(
            normalize_lexical_path(Path::new("../../etc/passwd")),
            PathBuf::from("../../etc/passwd")
        );

        let dir = std::env::temp_dir().join(format!(
            "astrcode-hostpaths-within-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!is_path_within(
            &dir.join("nonexistent")
                .join("..")
                .join("..")
                .join("outside"),
            &dir
        ));
        assert!(is_path_within(
            &dir.join("nonexistent").join("file.txt"),
            &dir
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sensitive_path_component_matching_handles_normalization_and_case() {
        for sensitive in [
            ".env",
            "./.env",
            "sub/.env",
            "src/../.env",
            ".ENV",
            "config/.env.production",
            ".git/config",
            "sub/.GIT/HEAD",
            ".ssh/id_rsa",
            "certs/server.KEY",
            "certs/ca.PEM",
            "secrets/credentials.json",
        ] {
            assert!(
                has_sensitive_path_component(Path::new(sensitive)),
                "expected sensitive: {sensitive}"
            );
        }
        for safe in [
            "src/lib.rs",
            ".gitignore",
            ".gitattributes",
            ".gitmodules",
            ".github/workflows/ci.yml",
            "src/../Cargo.toml",
        ] {
            assert!(
                !has_sensitive_path_component(Path::new(safe)),
                "expected non-sensitive: {safe}"
            );
        }
    }

    #[tokio::test]
    async fn json_state_async_round_trips_and_updates() {
        let root = std::env::temp_dir().join(format!(
            "astrcode-sdk-hostpaths-async-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let path = root.join("nested").join("state.json");

        assert_eq!(read_json_state_async::<u64>(&path).await.unwrap(), None);

        let initial_ref = String::from("hello");
        write_json_state_async(&path, &initial_ref.as_str())
            .await
            .unwrap();
        assert_eq!(
            read_json_state_async::<String>(&path).await.unwrap(),
            Some("hello".to_string())
        );

        let prev_len = update_json_state_async(&path, |cur: Option<String>| {
            let cur = cur.unwrap_or_default();
            let len = cur.len();
            Ok((Some(format!("{cur}-world")), len))
        })
        .await
        .unwrap();
        assert_eq!(prev_len, 5);
        assert_eq!(
            read_json_state_async::<String>(&path).await.unwrap(),
            Some("hello-world".to_string())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn canonicalize_workspace_path_enforces_sandbox_boundaries() {
        let temp = std::env::temp_dir().join(format!(
            "astrcode-hostpaths-sandbox-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        let root = temp.join("workspace");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(root.join("nested/file.txt"), "ok").unwrap();

        let resolved = canonicalize_workspace_path(&root, "nested/file.txt").unwrap();
        assert_eq!(
            resolved,
            root.canonicalize().unwrap().join("nested/file.txt")
        );

        assert!(matches!(
            canonicalize_workspace_path(&root, ""),
            Err(WorkspacePathError::EmptyPath)
        ));
        assert!(matches!(
            canonicalize_workspace_path(&root, "../outside.txt"),
            Err(WorkspacePathError::EscapesWorkspaceRoot)
        ));
        assert!(matches!(
            canonicalize_workspace_path(&root, "nested/file\0.txt"),
            Err(WorkspacePathError::ContainsNul)
        ));
        assert!(matches!(
            canonicalize_workspace_path(&root, "/etc/passwd"),
            Err(WorkspacePathError::AbsolutePathNotAllowed)
        ));

        let _ = std::fs::remove_dir_all(&temp);
    }
}
