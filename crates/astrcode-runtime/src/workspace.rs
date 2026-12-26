//! Session-scoped workspace inspection, controlled editing, search, and diff service.
//!
//! All paths are resolved relative to the target session's `working_dir` and validated
//! through [`astrcode_core::hostpaths::canonicalize_workspace_path`] and sensitive-path rules.

mod changes;
mod file;
mod search;
mod tree;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use astrcode_core::{
    hostpaths::{WorkspacePathError, has_sensitive_path_component},
    types::SessionId,
};
use astrcode_storage::SessionStore;
pub use changes::{
    WorkspaceChangeSource, WorkspaceChangeStatus, WorkspaceChangesSnapshot, WorkspaceFileChange,
    WorkspaceFileDiff,
};
pub use file::{WorkspaceFileContent, WorkspaceWriteResult};
pub use search::{WorkspaceSearchItem, WorkspaceSearchResult};
pub use tree::{WorkspaceTreeEntry, WorkspaceTreeEntryKind, WorkspaceTreeListing};

use crate::session_manager::{SessionManager, SessionManagerError};

/// Maximum file payload returned directly by [`WorkspaceService::read_file`] (2 MiB).
pub const MAX_WORKSPACE_FILE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum file payload accepted by [`WorkspaceService::write_file`] (4 MiB).
pub const MAX_WORKSPACE_WRITE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error("session not found")]
    SessionNotFound,
    #[error("invalid workspace path: {0}")]
    InvalidPath(String),
    #[error("access denied: {0}")]
    PermissionDenied(String),
    #[error("path not found: {0}")]
    NotFound(String),
    #[error("path is not a file: {0}")]
    NotAFile(String),
    #[error("path is not a directory: {0}")]
    NotADirectory(String),
    #[error("file too large: {0}")]
    TooLarge(String),
    #[error("file modified on disk; reload before saving")]
    Conflict { current_etag: String },
    #[error("workspace operation timed out")]
    Timeout,
    #[error(transparent)]
    Session(#[from] SessionManagerError),
    #[error("workspace I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("workspace task failed: {0}")]
    Internal(String),
}

impl From<WorkspacePathError> for WorkspaceError {
    fn from(error: WorkspacePathError) -> Self {
        match error {
            WorkspacePathError::EmptyPath
            | WorkspacePathError::ContainsNul
            | WorkspacePathError::AbsolutePathNotAllowed => Self::InvalidPath(error.to_string()),
            WorkspacePathError::EscapesWorkspaceRoot => Self::PermissionDenied(error.to_string()),
            WorkspacePathError::Io(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => {
                Self::NotFound(io_err.to_string())
            },
            WorkspacePathError::Io(io_err) => Self::Io(io_err),
        }
    }
}

/// Protocol-free application service for session-bound workspace reads, edits, search, and diffs.
#[derive(Clone)]
pub struct WorkspaceService {
    session_manager: Arc<SessionManager>,
    event_store: Arc<dyn SessionStore>,
}

impl WorkspaceService {
    pub fn new(session_manager: Arc<SessionManager>, event_store: Arc<dyn SessionStore>) -> Self {
        Self {
            session_manager,
            event_store,
        }
    }

    pub async fn list_tree(
        &self,
        session_id: &SessionId,
        relative_path: Option<&str>,
        depth: usize,
        include_ignored: bool,
    ) -> Result<WorkspaceTreeListing, WorkspaceError> {
        let root = self.session_working_dir(session_id).await?;
        let rel = relative_path.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            tree::list_tree_blocking(&root, rel.as_deref(), depth, include_ignored)
        })
        .await
        .map_err(|err| WorkspaceError::Internal(err.to_string()))?
    }

    pub async fn read_file(
        &self,
        session_id: &SessionId,
        relative_path: &str,
    ) -> Result<WorkspaceFileContent, WorkspaceError> {
        let root = self.session_working_dir(session_id).await?;
        let rel = relative_path.to_owned();
        tokio::task::spawn_blocking(move || file::read_file_blocking(&root, &rel))
            .await
            .map_err(|err| WorkspaceError::Internal(err.to_string()))?
    }

    pub async fn write_file(
        &self,
        session_id: &SessionId,
        relative_path: &str,
        content: String,
        expected_etag: Option<String>,
    ) -> Result<WorkspaceWriteResult, WorkspaceError> {
        if content.len() > MAX_WORKSPACE_WRITE_BYTES {
            return Err(WorkspaceError::TooLarge(format!(
                "file exceeds {} byte limit",
                MAX_WORKSPACE_WRITE_BYTES
            )));
        }
        let root = self.session_working_dir(session_id).await?;
        let rel = relative_path.to_owned();
        tokio::task::spawn_blocking(move || {
            file::write_file_blocking(&root, &rel, &content, expected_etag.as_deref())
        })
        .await
        .map_err(|err| WorkspaceError::Internal(err.to_string()))?
    }

    pub async fn search_files(
        &self,
        session_id: &SessionId,
        query: &str,
        limit: usize,
    ) -> Result<WorkspaceSearchResult, WorkspaceError> {
        let root = self.session_working_dir(session_id).await?;
        let query = query.to_owned();
        tokio::task::spawn_blocking(move || search::search_files_blocking(&root, &query, limit))
            .await
            .map_err(|err| WorkspaceError::Internal(err.to_string()))?
    }

    pub async fn search_files_in_dir(
        &self,
        working_dir: &Path,
        query: &str,
        limit: usize,
    ) -> Result<WorkspaceSearchResult, WorkspaceError> {
        let raw = working_dir.to_string_lossy();
        if working_dir.as_os_str().is_empty() || raw.contains('\0') || !working_dir.is_absolute() {
            return Err(WorkspaceError::InvalidPath(
                "workingDir must be an absolute path".into(),
            ));
        }
        if has_sensitive_path_component(working_dir) {
            return Err(WorkspaceError::PermissionDenied(format!(
                "sensitive path `{}` is not accessible",
                working_dir.display()
            )));
        }
        let meta = tokio::fs::metadata(working_dir).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                WorkspaceError::NotFound(working_dir.display().to_string())
            } else {
                WorkspaceError::Io(err)
            }
        })?;
        if !meta.is_dir() {
            return Err(WorkspaceError::NotADirectory(
                working_dir.display().to_string(),
            ));
        }
        let root = tokio::fs::canonicalize(working_dir).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                WorkspaceError::NotFound(working_dir.display().to_string())
            } else {
                WorkspaceError::Io(err)
            }
        })?;
        if has_sensitive_path_component(&root) {
            return Err(WorkspaceError::PermissionDenied(format!(
                "sensitive path `{}` is not accessible",
                working_dir.display()
            )));
        }
        let query = query.to_owned();
        tokio::task::spawn_blocking(move || search::search_files_blocking(&root, &query, limit))
            .await
            .map_err(|err| WorkspaceError::Internal(err.to_string()))?
    }

    pub async fn list_changes(
        &self,
        session_id: &SessionId,
    ) -> Result<WorkspaceChangesSnapshot, WorkspaceError> {
        let root = self.session_working_dir(session_id).await?;
        changes::list_changes(&root, session_id, &self.event_store).await
    }

    pub async fn file_diff(
        &self,
        session_id: &SessionId,
        relative_path: &str,
    ) -> Result<WorkspaceFileDiff, WorkspaceError> {
        let root = self.session_working_dir(session_id).await?;
        changes::file_diff(&root, session_id, relative_path, &self.event_store).await
    }

    async fn session_working_dir(&self, session_id: &SessionId) -> Result<PathBuf, WorkspaceError> {
        let read_model = self
            .session_manager
            .read_model(session_id)
            .await
            .map_err(|error| {
                if error.is_not_found() {
                    WorkspaceError::SessionNotFound
                } else {
                    WorkspaceError::Session(error)
                }
            })?;
        let dir = PathBuf::from(&read_model.identity.working_dir);
        let canonical = tokio::fs::canonicalize(&dir)
            .await
            .map_err(|_| WorkspaceError::NotFound(read_model.identity.working_dir.clone()))?;
        Ok(canonical)
    }
}

pub(super) fn resolve_existing_workspace_path(
    root: &Path,
    relative: &str,
) -> Result<(PathBuf, String), WorkspaceError> {
    let normalized = relative.trim().replace('\\', "/");
    let stripped = normalized.trim_start_matches("./");
    if stripped.is_empty() {
        return Err(WorkspaceError::InvalidPath("path must not be empty".into()));
    }
    if has_sensitive_path_component(Path::new(stripped)) {
        return Err(WorkspaceError::PermissionDenied(format!(
            "sensitive path `{stripped}` is not accessible"
        )));
    }
    if stripped.contains('\0') {
        return Err(astrcode_core::hostpaths::WorkspacePathError::ContainsNul.into());
    }
    astrcode_core::hostpaths::validate_relative_path_components(Path::new(stripped))?;
    let canon_root = root.canonicalize()?;
    let resolved = canon_root.join(stripped).canonicalize()?;
    let rel = resolved
        .strip_prefix(&canon_root)
        .map_err(|_| WorkspaceError::PermissionDenied("path escapes workspace root".into()))?;
    let rel_str = normalize_rel_display(rel);
    if has_sensitive_path_component(Path::new(&rel_str)) {
        return Err(WorkspaceError::PermissionDenied(format!(
            "sensitive path `{rel_str}` is not accessible"
        )));
    }
    Ok((resolved, rel_str))
}

pub(super) fn normalize_rel_display(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_owned()
}

pub(super) fn compute_etag(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(bytes);
    astrcode_core::types::encode_lower_hex(&digest)
}

/// Compute SHA-256 etag of a regular file via bounded streaming reads without loading the whole
/// file into memory. Returns [`WorkspaceError::TooLarge`] if the file exceeds `max_bytes`.
pub(super) fn compute_file_etag_bounded(
    path: &Path,
    max_bytes: usize,
) -> Result<String, WorkspaceError> {
    use std::io::Read as _;

    use sha2::{Digest, Sha256};

    let mut file = astrcode_core::hostpaths::open_file_no_follow(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0usize;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n);
        if total > max_bytes {
            return Err(WorkspaceError::TooLarge(format!(
                "file exceeds {max_bytes} byte limit"
            )));
        }
        hasher.update(&buf[..n]);
    }
    Ok(astrcode_core::types::encode_lower_hex(&hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_read_write_search_and_sandbox_checks_work_end_to_end() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let outside = temp.path().join("outside.txt");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(&outside, "secret").unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("src/binary.bin"), [0u8, 1, 2, 3, 255]).unwrap();
        std::fs::write(root.join(".env"), "SECRET=1").unwrap();
        std::fs::write(root.join("target/ignored.rs"), "// ignored").unwrap();

        // Tree excludes ignored build dir and sensitive files by default.
        let listing = tree::list_tree_blocking(&root, None, 2, false).unwrap();
        let paths: Vec<&str> = listing.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"src"));
        assert!(paths.contains(&"Cargo.toml"));
        assert!(!paths.contains(&"target"));
        assert!(!paths.contains(&".env"));

        // Read text + binary + sensitive + traversal.
        let main_file = file::read_file_blocking(&root, "src/main.rs").unwrap();
        assert_eq!(main_file.path, "src/main.rs");
        assert_eq!(main_file.content, "fn main() {}\n");
        assert!(!main_file.is_binary);
        assert!(!main_file.truncated);
        assert_eq!(main_file.total_lines, 1);

        let bin_file = file::read_file_blocking(&root, "src/binary.bin").unwrap();
        assert!(bin_file.is_binary);
        assert!(bin_file.content.is_empty());

        assert!(matches!(
            file::read_file_blocking(&root, ".env"),
            Err(WorkspaceError::PermissionDenied(_))
        ));
        assert!(matches!(
            file::read_file_blocking(&root, "../outside.txt"),
            Err(WorkspaceError::PermissionDenied(_))
        ));

        // Optimistic lock conflict and valid atomic write.
        let conflict = file::write_file_blocking(
            &root,
            "src/main.rs",
            "fn main() { println!(\"hi\"); }\n",
            Some("stale-etag"),
        );
        assert!(matches!(conflict, Err(WorkspaceError::Conflict { .. })));

        let saved = file::write_file_blocking(
            &root,
            "src/main.rs",
            "fn main() { println!(\"hi\"); }\n",
            Some(&main_file.etag),
        )
        .unwrap();
        assert_ne!(saved.etag, main_file.etag);
        assert_eq!(
            std::fs::read_to_string(root.join("src/main.rs")).unwrap(),
            "fn main() { println!(\"hi\"); }\n"
        );

        // Search respects ignored dirs, handles empty query, and ranks basename matches.
        let search = search::search_files_blocking(&root, "main", 20).unwrap();
        assert_eq!(search.items.len(), 1);
        assert_eq!(search.items[0].path, "src/main.rs");

        let empty_search = search::search_files_blocking(&root, "", 20).unwrap();
        assert!(empty_search.items.iter().any(|i| i.path == "src/main.rs"));
        assert!(!empty_search.items.iter().any(|i| i.path == ".env"));

        // Oversized (> 2 MiB) file is bounded-read and marked truncated with empty etag.
        let huge = "a".repeat(MAX_WORKSPACE_FILE_BYTES + 1024);
        std::fs::write(root.join("huge.txt"), &huge).unwrap();
        let huge_read = file::read_file_blocking(&root, "huge.txt").unwrap();
        assert!(huge_read.truncated);
        assert_eq!(huge_read.content.len(), MAX_WORKSPACE_FILE_BYTES);
        assert_eq!(huge_read.bytes, huge.len() as u64);
        assert!(huge_read.etag.is_empty());

        // Symlink pointing outside workspace must be rejected (skipped on Windows without symlink
        // privileges).
        let link_path = root.join("escape_link.txt");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &link_path).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&outside, &link_path).is_ok();
        if linked {
            assert!(matches!(
                file::read_file_blocking(&root, "escape_link.txt"),
                Err(WorkspaceError::PermissionDenied(_))
            ));
        }
    }

    #[tokio::test]
    async fn git_changes_and_diff_work_when_working_dir_is_repo_subdirectory() {
        let temp = tempfile::tempdir().unwrap();
        let repo_root = temp.path().join("repo");
        let subdir = repo_root.join("packages/app");
        std::fs::create_dir_all(subdir.join("src")).unwrap();
        std::fs::write(repo_root.join("README.md"), "root\n").unwrap();
        std::fs::write(subdir.join("src/index.ts"), "export const v = 1;\n").unwrap();

        let git_ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo_root)
            .status()
            .is_ok_and(|s| s.success());
        if !git_ok {
            return;
        }
        for args in [
            &["config", "user.email", "test@astrcode.local"][..],
            &["config", "user.name", "AstrCode Test"][..],
            &["add", "."][..],
            &["commit", "-q", "-m", "init"][..],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&repo_root)
                    .status()
                    .unwrap()
                    .success()
            );
        }

        // Edit a file inside the subdir and another outside the subdir.
        std::fs::write(repo_root.join("README.md"), "root modified\n").unwrap();
        std::fs::write(subdir.join("src/index.ts"), "export const v = 2;\n").unwrap();
        std::fs::write(subdir.join("src/extra.ts"), "export const extra = true;\n").unwrap();

        let store: Arc<dyn SessionStore> =
            Arc::new(astrcode_storage::in_memory::InMemoryEventStore::new());
        let sid = SessionId::from("subdir-test");
        let snapshot = changes::list_changes(&subdir, &sid, &store).await.unwrap();
        assert_eq!(snapshot.source, WorkspaceChangeSource::Git);
        assert!(!snapshot.truncated);
        let paths: Vec<&str> = snapshot.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["src/extra.ts", "src/index.ts"]);

        let diff = changes::file_diff(&subdir, &sid, "src/index.ts", &store)
            .await
            .unwrap();
        assert_eq!(diff.status, WorkspaceChangeStatus::Modified);
        assert!(diff.original_content.contains("v = 1"));
        assert!(diff.modified_content.contains("v = 2"));
        assert!(!diff.truncated);
    }
}
