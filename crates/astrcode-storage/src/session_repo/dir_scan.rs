//! 项目/会话目录扫描与路径布局。
//!
//! 目录结构:
//! `~/.astrcode/projects/<project>/sessions/<session>/[subagents/<extension>/<child>/...]`

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use astrcode_core::types::{SessionId, project_key_from_path};

use super::{FileSystemSessionRepository, validate_storage_session_id};
use crate::{SessionPathResolver, StorageError, durable_write::spawn_blocking_storage};

/// 判断目录是否位于 subagents 子树下。
pub(super) fn is_subagent_dir(dir: &Path) -> bool {
    dir.ancestors()
        .any(|a| a.file_name().is_some_and(|n| n == "subagents"))
}

/// 会话目录内由存储层维护的元数据目录，扫描会话目录时必须跳过。
fn is_session_metadata_dir(name: &str) -> bool {
    matches!(
        name,
        ".recycled" | "subagents" | "snapshots" | "compact-snapshots" | "tool-results"
    )
}

fn source_extension_dir_component(source_extension: &str) -> Result<String, StorageError> {
    if source_extension.is_empty() {
        return Err(StorageError::InvalidId(
            "source_extension cannot be empty".into(),
        ));
    }

    let mut encoded = String::new();
    for byte in source_extension.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    Ok(encoded)
}

impl FileSystemSessionRepository {
    /// 根据 `working_dir` 计算新会话的存储目录。
    fn session_dir_from_working_dir(&self, working_dir: &str, id: &SessionId) -> PathBuf {
        let project_key = project_key_from_path(&PathBuf::from(working_dir));
        self.projects_base
            .join(project_key)
            .join("sessions")
            .join(id.as_str())
    }

    /// 扫描 projects_base 下所有项目目录，返回其 sessions 子目录列表。
    /// 在所有项目目录中查找指定会话的目录。
    ///
    /// 优先查内存缓存，再查 SQLite 路径提示并二次校验磁盘目录，最后回退到磁盘扫描。
    pub(super) async fn find_session_dir(&self, id: &SessionId) -> Option<PathBuf> {
        if let Some(meta) = self.sessions.read().get(id).cloned() {
            return Some(meta.dir.clone());
        }

        let projects_base = self.projects_base.clone();
        let index = std::sync::Arc::clone(&self.index);
        let id = id.clone();
        match tokio::task::spawn_blocking(move || {
            if let Some(hint) = index.lookup_dir(&id, false)
                && hint.starts_with(&projects_base)
                && hint.is_dir()
            {
                return Some(hint);
            }
            find_session_dir_blocking(&projects_base, &id)
        })
        .await
        {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(%error, "session dir scan blocking task failed");
                None
            },
        }
    }

    pub(super) async fn existing_session_dir(
        &self,
        id: &SessionId,
    ) -> Result<PathBuf, StorageError> {
        self.find_session_dir(id)
            .await
            .ok_or_else(|| StorageError::NotFound(id.clone()))
    }

    pub(super) async fn new_session_dir(
        &self,
        session_id: &SessionId,
        working_dir: &str,
        parent_session_id: Option<&SessionId>,
        source_extension: Option<&str>,
    ) -> Result<PathBuf, StorageError> {
        match parent_session_id {
            Some(parent_id) => {
                let extension = source_extension.ok_or_else(|| {
                    StorageError::InvalidId(
                        "child session requires source_extension to choose subagents directory"
                            .into(),
                    )
                })?;
                let parent_dir = self.existing_session_dir(parent_id).await?;
                let extension_dir = source_extension_dir_component(extension)?;
                Ok(parent_dir
                    .join("subagents")
                    .join(extension_dir)
                    .join(session_id.as_str()))
            },
            None => Ok(self.session_dir_from_working_dir(working_dir, session_id)),
        }
    }

    /// 在所有项目的 subagents/.recycled/{extension}/ 目录中搜索指定 session。
    pub(super) async fn find_recycled_session_dir(&self, id: &SessionId) -> Option<PathBuf> {
        let projects_base = self.projects_base.clone();
        let index = std::sync::Arc::clone(&self.index);
        let id = id.clone();
        match tokio::task::spawn_blocking(move || {
            if let Some(hint) = index.lookup_dir(&id, true)
                && hint.starts_with(&projects_base)
                && hint.is_dir()
            {
                return Some(hint);
            }
            find_recycled_session_dir_blocking(&projects_base, &id)
        })
        .await
        {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(%error, "recycled session dir scan blocking task failed");
                None
            },
        }
    }

    /// 列出根会话的 id → 目录映射,合并内存缓存与磁盘扫描,不打开任何文件。
    ///
    /// 子 agent 会话存放在 `subagents/<extension>/<child>/`，由 `find_session_dir` 按需解析，
    /// 不出现在根会话列表中。磁盘扫描容错:不可读的项目目录被跳过。
    pub(super) async fn list_root_session_locations(
        &self,
    ) -> Result<BTreeMap<SessionId, PathBuf>, StorageError> {
        let locations: BTreeMap<SessionId, PathBuf> = self
            .sessions
            .read()
            .iter()
            .filter(|(_, meta)| !is_subagent_dir(&meta.dir))
            .map(|(id, meta)| (id.clone(), meta.dir.clone()))
            .collect();
        let projects_base = self.projects_base.clone();
        spawn_blocking_storage("root session scan", move || {
            Ok(collect_root_session_locations_blocking(
                &projects_base,
                locations,
            ))
        })
        .await
    }

    /// Scans active root and nested subagent session directories without opening logs.
    pub(super) async fn list_all_session_locations(
        &self,
    ) -> Result<BTreeMap<SessionId, PathBuf>, StorageError> {
        let locations: BTreeMap<SessionId, PathBuf> = self
            .sessions
            .read()
            .iter()
            .map(|(id, meta)| (id.clone(), meta.dir.clone()))
            .collect();
        let projects_base = self.projects_base.clone();
        spawn_blocking_storage("all session scan", move || {
            list_all_session_locations_blocking(&projects_base, locations)
        })
        .await
    }
}

fn all_session_roots_blocking(projects_base: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let Ok(entries) = std::fs::read_dir(projects_base) else {
        return roots;
    };
    for entry in entries.flatten() {
        let sessions_dir = entry.path().join("sessions");
        if sessions_dir.is_dir() {
            roots.push(sessions_dir);
        }
    }
    roots
}

fn all_session_roots_strict_blocking(projects_base: &Path) -> Result<Vec<PathBuf>, StorageError> {
    let entries = match std::fs::read_dir(projects_base) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut roots = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let sessions_dir = entry.path().join("sessions");
        match std::fs::metadata(&sessions_dir) {
            Ok(metadata) if metadata.is_dir() => roots.push(sessions_dir),
            Ok(_) => {},
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
            Err(error) => return Err(error.into()),
        }
    }
    Ok(roots)
}

fn find_session_dir_blocking(projects_base: &Path, id: &SessionId) -> Option<PathBuf> {
    for root in all_session_roots_blocking(projects_base) {
        let dir = root.join(id.as_str());
        if dir.is_dir() {
            return Some(dir);
        }
        if let Some(found) = search_subagents_tree_blocking(&root, id) {
            return Some(found);
        }
    }
    None
}

fn search_subagents_tree_blocking(base: &Path, id: &SessionId) -> Option<PathBuf> {
    let mut stack = vec![base.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let subagents = entry.path().join("subagents");
            if !subagents.is_dir() {
                continue;
            }
            let Ok(extension_entries) = std::fs::read_dir(&subagents) else {
                continue;
            };
            for extension_entry in extension_entries.flatten() {
                if extension_entry.file_name() == ".recycled" {
                    continue;
                }
                let extension_dir = extension_entry.path();
                let candidate = extension_dir.join(id.as_str());
                if candidate.is_dir() {
                    return Some(candidate);
                }
                stack.push(extension_dir);
            }
        }
    }
    None
}

fn find_recycled_session_dir_blocking(projects_base: &Path, id: &SessionId) -> Option<PathBuf> {
    for root in all_session_roots_blocking(projects_base) {
        if let Some(found) = search_recycled_in_root_blocking(&root, id) {
            return Some(found);
        }
    }
    None
}

fn search_recycled_in_root_blocking(sessions_root: &Path, id: &SessionId) -> Option<PathBuf> {
    let mut stack = vec![sessions_root.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let name = entry.file_name();
            if is_session_metadata_dir(&name.to_string_lossy()) {
                continue;
            }
            let session_dir = entry.path();
            let recycled_dir = session_dir.join("subagents").join(".recycled");
            if recycled_dir.is_dir()
                && let Ok(extension_entries) = std::fs::read_dir(&recycled_dir)
            {
                for extension_entry in extension_entries.flatten() {
                    let candidate = extension_entry.path().join(id.as_str());
                    if candidate.is_dir() {
                        return Some(candidate);
                    }
                }
            }
            let subagents = session_dir.join("subagents");
            if subagents.is_dir()
                && let Ok(extension_entries) = std::fs::read_dir(&subagents)
            {
                for extension_entry in extension_entries.flatten() {
                    if extension_entry.file_name() == ".recycled" {
                        continue;
                    }
                    if extension_entry.file_type().is_ok_and(|t| t.is_dir()) {
                        stack.push(extension_entry.path());
                    }
                }
            }
        }
    }
    None
}

fn collect_root_session_locations_blocking(
    projects_base: &Path,
    mut locations: BTreeMap<SessionId, PathBuf>,
) -> BTreeMap<SessionId, PathBuf> {
    for base_path in all_session_roots_blocking(projects_base) {
        let Ok(entries) = std::fs::read_dir(&base_path) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if is_session_metadata_dir(&name_str) {
                continue;
            }
            locations
                .entry(SessionId::from(name_str.into_owned()))
                .or_insert_with(|| entry.path());
        }
    }
    locations
}

fn list_all_session_locations_blocking(
    projects_base: &Path,
    mut locations: BTreeMap<SessionId, PathBuf>,
) -> Result<BTreeMap<SessionId, PathBuf>, StorageError> {
    for sessions_root in all_session_roots_strict_blocking(projects_base)? {
        let mut containers = vec![sessions_root];
        while let Some(container) = containers.pop() {
            let entries = match std::fs::read_dir(&container) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            for entry in entries {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if is_session_metadata_dir(&name) {
                    continue;
                }
                let session_id = SessionId::from(name.into_owned());
                let session_dir = entry.path();
                match std::fs::metadata(FileSystemSessionRepository::event_log_path(
                    &session_dir,
                    &session_id,
                )) {
                    Ok(metadata) if metadata.is_file() => {},
                    Ok(_) => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                }
                locations
                    .entry(session_id)
                    .or_insert_with(|| session_dir.clone());
                let subagents = session_dir.join("subagents");
                let extensions = match std::fs::read_dir(&subagents) {
                    Ok(entries) => entries,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                };
                for extension in extensions {
                    let extension = extension?;
                    if extension.file_name() != ".recycled" && extension.file_type()?.is_dir() {
                        containers.push(extension.path());
                    }
                }
            }
        }
    }
    Ok(locations)
}

#[async_trait::async_trait]
impl SessionPathResolver for FileSystemSessionRepository {
    async fn session_store_dir(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<PathBuf>, StorageError> {
        Ok(self.find_session_dir(session_id).await)
    }

    async fn planned_session_store_dir(
        &self,
        session_id: &SessionId,
        working_dir: &str,
        parent_session_id: Option<&SessionId>,
        source_extension: Option<&str>,
    ) -> Result<Option<PathBuf>, StorageError> {
        validate_storage_session_id(session_id)?;
        self.new_session_dir(session_id, working_dir, parent_session_id, source_extension)
            .await
            .map(Some)
    }
}
