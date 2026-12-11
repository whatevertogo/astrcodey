use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use astrcode_core::permission::{ApprovalDecision, ApprovalMode};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApprovalHistoryFile {
    #[serde(default)]
    allowed_always: BTreeSet<String>,
    #[serde(default)]
    denied_always: BTreeSet<String>,
}

/// 会话级 AllowAlways / DenyAlways 记忆。
///
/// 失败语义：
/// - `ensure_loaded` 失败时保持 `Uninitialized`，后续仍 fail-closed 重试加载，文件修复后可恢复。
/// - `record_decision` 写盘失败时不更新内存且返回 `Err`，但保持 `Ready`，避免单次瞬态 I/O
///   锁死整个会话。
pub(crate) struct ApprovalHistoryStore {
    inner: Mutex<ApprovalHistoryState>,
    persistence: AsyncMutex<ApprovalHistoryPersistence>,
}

enum ApprovalHistoryState {
    Uninitialized,
    Ready(ApprovalHistoryFile),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApprovalMemoryLookup {
    AllowedAlways,
    DeniedAlways,
    NotRemembered,
    Uninitialized,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RequirementMemoryDecision {
    Allow,
    Deny { reason: String },
    Ask,
}

enum ApprovalHistoryPersistence {
    Uninitialized,
    Ready(Option<PathBuf>),
}

#[derive(Clone, Debug, thiserror::Error)]
#[error("{message}")]
pub(crate) struct ApprovalHistoryError {
    message: String,
}

impl ApprovalHistoryError {
    fn new(operation: &str, path: &Path, error: impl std::fmt::Display) -> Self {
        Self {
            message: format!(
                "failed to {operation} session approval history at {}: {error}",
                path.display()
            ),
        }
    }

    fn path_changed(previous: Option<&Path>, current: Option<&Path>) -> Self {
        Self {
            message: format!(
                "session approval history path changed from {} to {}",
                display_optional_path(previous),
                display_optional_path(current)
            ),
        }
    }

    fn uninitialized() -> Self {
        Self {
            message: "session approval history was used before initialization".into(),
        }
    }
}

impl Default for ApprovalHistoryStore {
    fn default() -> Self {
        Self {
            inner: Mutex::new(ApprovalHistoryState::Uninitialized),
            persistence: AsyncMutex::new(ApprovalHistoryPersistence::Uninitialized),
        }
    }
}

impl ApprovalHistoryStore {
    #[cfg(test)]
    pub(crate) fn in_memory_ready() -> Self {
        Self {
            inner: Mutex::new(ApprovalHistoryState::Ready(ApprovalHistoryFile::default())),
            persistence: AsyncMutex::new(ApprovalHistoryPersistence::Ready(None)),
        }
    }

    pub(crate) fn is_initialized(&self) -> bool {
        matches!(*self.inner.lock(), ApprovalHistoryState::Ready(_))
    }

    pub(crate) async fn ensure_loaded(
        &self,
        path: Option<&Path>,
    ) -> Result<(), ApprovalHistoryError> {
        let mut persistence = self.persistence.lock().await;
        if let ApprovalHistoryPersistence::Ready(previous) = &*persistence {
            if previous.as_deref() == path {
                return Ok(());
            }
            return Err(ApprovalHistoryError::path_changed(
                previous.as_deref(),
                path,
            ));
        }

        let history = match path {
            Some(path) => match tokio::fs::read_to_string(path).await {
                Ok(text) => serde_json::from_str(&text)
                    .map_err(|error| ApprovalHistoryError::new("parse", path, error))?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    ApprovalHistoryFile::default()
                },
                Err(error) => return Err(ApprovalHistoryError::new("read", path, error)),
            },
            None => ApprovalHistoryFile::default(),
        };

        *self.inner.lock() = ApprovalHistoryState::Ready(history);
        *persistence = ApprovalHistoryPersistence::Ready(path.map(Path::to_path_buf));
        Ok(())
    }

    pub(crate) fn lookup(&self, rule_key: &str) -> ApprovalMemoryLookup {
        let guard = self.inner.lock();
        match &*guard {
            ApprovalHistoryState::Uninitialized => ApprovalMemoryLookup::Uninitialized,
            ApprovalHistoryState::Ready(history) => {
                if history.denied_always.contains(rule_key) {
                    ApprovalMemoryLookup::DeniedAlways
                } else if history.allowed_always.contains(rule_key) {
                    ApprovalMemoryLookup::AllowedAlways
                } else {
                    ApprovalMemoryLookup::NotRemembered
                }
            },
        }
    }

    /// 统一解析单条审批要求：未初始化 fail-closed、`DenyAlways` 优先于 Yolo、
    /// `AllowAlways` 与 Yolo 仅跳过交互弹窗。
    pub(crate) fn resolve_requirement(
        &self,
        rule_key: Option<&str>,
        approval_mode: ApprovalMode,
        rule_scope_label: Option<&str>,
    ) -> RequirementMemoryDecision {
        let Some(key) = rule_key else {
            if !self.is_initialized() {
                return RequirementMemoryDecision::Deny {
                    reason: ApprovalHistoryError::uninitialized().to_string(),
                };
            }
            return if approval_mode == ApprovalMode::Yolo {
                RequirementMemoryDecision::Allow
            } else {
                RequirementMemoryDecision::Ask
            };
        };
        match self.lookup(key) {
            ApprovalMemoryLookup::Uninitialized => RequirementMemoryDecision::Deny {
                reason: ApprovalHistoryError::uninitialized().to_string(),
            },
            ApprovalMemoryLookup::DeniedAlways => {
                let reason = match rule_scope_label {
                    Some(scope) => {
                        format!("Denied by session approval memory for {scope} rule `{key}`")
                    },
                    None => format!("Denied by session approval memory ({key})"),
                };
                RequirementMemoryDecision::Deny { reason }
            },
            ApprovalMemoryLookup::AllowedAlways => RequirementMemoryDecision::Allow,
            ApprovalMemoryLookup::NotRemembered => {
                if approval_mode == ApprovalMode::Yolo {
                    RequirementMemoryDecision::Allow
                } else {
                    RequirementMemoryDecision::Ask
                }
            },
        }
    }

    pub(crate) async fn record_decision(
        &self,
        rule_key: Option<&str>,
        decision: ApprovalDecision,
    ) -> Result<(), ApprovalHistoryError> {
        let Some(key) = rule_key.filter(|k| !k.is_empty()) else {
            return Ok(());
        };
        if !matches!(
            decision,
            ApprovalDecision::AllowAlways | ApprovalDecision::DenyAlways
        ) {
            return Ok(());
        }

        let persistence = self.persistence.lock().await;
        let path = match &*persistence {
            ApprovalHistoryPersistence::Ready(path) => path.clone(),
            ApprovalHistoryPersistence::Uninitialized => {
                return Err(ApprovalHistoryError::uninitialized());
            },
        };

        let mut candidate = match &*self.inner.lock() {
            ApprovalHistoryState::Ready(history) => history.clone(),
            ApprovalHistoryState::Uninitialized => {
                return Err(ApprovalHistoryError::uninitialized());
            },
        };
        candidate.record_decision(key, decision);
        if let Some(path) = path.as_deref() {
            persist_history(path, &candidate).await?;
        }
        *self.inner.lock() = ApprovalHistoryState::Ready(candidate);
        Ok(())
    }
}

impl ApprovalHistoryFile {
    fn record_decision(&mut self, key: &str, decision: ApprovalDecision) {
        match decision {
            ApprovalDecision::AllowAlways => {
                self.denied_always.remove(key);
                self.allowed_always.insert(key.to_string());
            },
            ApprovalDecision::DenyAlways => {
                self.allowed_always.remove(key);
                self.denied_always.insert(key.to_string());
            },
            ApprovalDecision::AllowOnce | ApprovalDecision::DenyOnce => {},
        }
    }
}

async fn persist_history(
    path: &Path,
    history: &ApprovalHistoryFile,
) -> Result<(), ApprovalHistoryError> {
    let text = serde_json::to_string_pretty(history)
        .map_err(|error| ApprovalHistoryError::new("serialize", path, error))?;
    let path = path.to_path_buf();
    let task_path = path.clone();
    tokio::task::spawn_blocking(move || replace_history_file(&task_path, text.as_bytes()))
        .await
        .map_err(|error| ApprovalHistoryError::new("join persistence task for", &path, error))?
}

fn replace_history_file(path: &Path, content: &[u8]) -> Result<(), ApprovalHistoryError> {
    let parent = path.parent().ok_or_else(|| {
        ApprovalHistoryError::new(
            "resolve parent directory for",
            path,
            "path has no parent directory",
        )
    })?;
    let parent_created = !parent.exists();
    std::fs::create_dir_all(parent)
        .map_err(|error| ApprovalHistoryError::new("create directory for", path, error))?;
    if parent_created {
        astrcode_core::hostpaths::sync_directory(
            parent.parent().filter(|p| !p.as_os_str().is_empty()),
        )
        .map_err(|error| ApprovalHistoryError::new("sync directory for", path, error))?;
    }
    astrcode_core::hostpaths::write_file_atomic_bytes_with_mode(path, content, Some(0o600))
        .map_err(|error| ApprovalHistoryError::new("replace", path, error))
}

fn display_optional_path(path: Option<&Path>) -> String {
    path.map_or_else(|| "<memory>".into(), |path| path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn load_and_persist_fail_closed_and_recover_after_transient_io_error() {
        let temp = tempfile::tempdir().unwrap();
        let corrupt_path = temp.path().join("corrupt.json");
        tokio::fs::write(&corrupt_path, "{not json").await.unwrap();

        let corrupt_store = ApprovalHistoryStore::default();
        let error = corrupt_store
            .ensure_loaded(Some(&corrupt_path))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("failed to parse"));
        assert_eq!(
            corrupt_store.lookup("tool:shell"),
            ApprovalMemoryLookup::Uninitialized
        );
        assert!(matches!(
            corrupt_store.resolve_requirement(Some("tool:shell"), ApprovalMode::Yolo, None),
            RequirementMemoryDecision::Deny { .. }
        ));
        assert!(matches!(
            corrupt_store.resolve_requirement(None, ApprovalMode::Yolo, None),
            RequirementMemoryDecision::Deny { .. }
        ));

        let persisted_path = temp.path().join("persisted.json");
        let persisted_store = ApprovalHistoryStore::default();
        persisted_store
            .ensure_loaded(Some(&persisted_path))
            .await
            .unwrap();
        persisted_store
            .record_decision(Some("tool:shell"), ApprovalDecision::AllowAlways)
            .await
            .unwrap();
        let reloaded_store = ApprovalHistoryStore::default();
        reloaded_store
            .ensure_loaded(Some(&persisted_path))
            .await
            .unwrap();
        assert_eq!(
            reloaded_store.lookup("tool:shell"),
            ApprovalMemoryLookup::AllowedAlways
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = tokio::fs::metadata(&persisted_path)
                .await
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let blocked_parent = temp.path().join("history");
        tokio::fs::create_dir(&blocked_parent).await.unwrap();
        let history_path = blocked_parent.join("approval-history.json");
        let persistence_store = ApprovalHistoryStore::default();
        persistence_store
            .ensure_loaded(Some(&history_path))
            .await
            .unwrap();
        persistence_store
            .record_decision(Some("tool:shell"), ApprovalDecision::AllowAlways)
            .await
            .unwrap();
        let saved_parent = temp.path().join("saved-history");
        tokio::fs::rename(&blocked_parent, &saved_parent)
            .await
            .unwrap();
        tokio::fs::write(&blocked_parent, "not a directory")
            .await
            .unwrap();

        // Transient write failure fails closed without mutating memory.
        let error = persistence_store
            .record_decision(Some("tool:shell"), ApprovalDecision::DenyAlways)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("failed to create directory"));
        assert_eq!(
            persistence_store.lookup("tool:shell"),
            ApprovalMemoryLookup::AllowedAlways
        );

        // Once the transient I/O block clears, the store recovers without restarting the session.
        tokio::fs::remove_file(&blocked_parent).await.unwrap();
        tokio::fs::rename(&saved_parent, &blocked_parent)
            .await
            .unwrap();
        persistence_store
            .record_decision(Some("tool:shell"), ApprovalDecision::DenyAlways)
            .await
            .unwrap();
        assert_eq!(
            persistence_store.lookup("tool:shell"),
            ApprovalMemoryLookup::DeniedAlways
        );
        assert!(matches!(
            persistence_store.resolve_requirement(Some("tool:shell"), ApprovalMode::Yolo, None),
            RequirementMemoryDecision::Deny { .. }
        ));

        let cleanup_parent = temp.path().join("rename-failure");
        tokio::fs::create_dir(&cleanup_parent).await.unwrap();
        let cleanup_path = cleanup_parent.join("approval-history.json");
        let cleanup_store = ApprovalHistoryStore::default();
        cleanup_store
            .ensure_loaded(Some(&cleanup_path))
            .await
            .unwrap();
        tokio::fs::create_dir(&cleanup_path).await.unwrap();
        let error = cleanup_store
            .record_decision(Some("tool:shell"), ApprovalDecision::AllowAlways)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("failed to replace"));
        assert_eq!(
            cleanup_store.lookup("tool:shell"),
            ApprovalMemoryLookup::NotRemembered
        );
        let mut entries = tokio::fs::read_dir(&cleanup_parent).await.unwrap();
        assert_eq!(
            entries.next_entry().await.unwrap().unwrap().path(),
            cleanup_path
        );
        assert!(entries.next_entry().await.unwrap().is_none());
    }
}
