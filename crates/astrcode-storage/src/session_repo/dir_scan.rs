//! 项目/会话目录扫描与路径布局。
//!
//! 目录结构:
//! `~/.astrcode/projects/<project>/sessions/<session>/[subagents/<extension>/<child>/...]`

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fmt::Write as _,
    path::{Component, Path, PathBuf},
};

use astrcode_core::types::{SessionId, project_key_from_path};

use super::{FileSystemSessionRepository, session_index::DirLookup, validate_storage_session_id};
use crate::{SessionPathResolver, StorageError, durable_write::spawn_blocking_storage};

/// 判断目录是否位于 `projects_base` 之下的 subagents 子树中。
///
/// 仅检查相对 `projects_base` 的路径段（跳过 `<project>/sessions/<root>` 前缀），
/// 避免 `projects_base` 上层祖先或项目名恰好为 `subagents` 时误判根会话。
pub(super) fn is_subagent_dir(dir: &Path, projects_base: &Path) -> bool {
    let relative = match dir.strip_prefix(projects_base) {
        Ok(relative) => relative,
        Err(_) => {
            if let (Ok(canon_dir), Ok(canon_base)) = (
                std::fs::canonicalize(dir),
                std::fs::canonicalize(projects_base),
            ) && let Ok(relative) = canon_dir.strip_prefix(&canon_base)
            {
                return rel_is_subagent_dir(relative);
            }
            return false;
        },
    };
    rel_is_subagent_dir(relative)
}

fn rel_is_subagent_dir(relative: &Path) -> bool {
    relative
        .components()
        .skip(3)
        .any(|component| matches!(component, Component::Normal(name) if name == "subagents"))
}

/// 会话目录内由存储层维护的元数据目录，扫描会话目录时必须跳过。
fn is_session_metadata_dir(name: &str) -> bool {
    matches!(
        name,
        ".recycled"
            | "subagents"
            | "compact-snapshots"
            | "tool-results"
            | "blobs"
            | "event-consumers"
    )
}

/// 校验来自 SQLite 索引的会话目录提示，防止损坏或恶意行诱导删除/重命名越界目录。
fn validate_indexed_session_dir(
    projects_base: &Path,
    hint: &Path,
    id: &SessionId,
    recycled: bool,
) -> Option<PathBuf> {
    if hint
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return None;
    }
    if hint.file_name() != Some(OsStr::new(id.as_str())) {
        return None;
    }
    let canon_base = std::fs::canonicalize(projects_base).ok()?;
    let canon_hint = std::fs::canonicalize(hint).ok()?;
    if !canon_hint.is_dir()
        || !canon_hint.starts_with(&canon_base)
        || canon_hint == canon_base
        || canon_hint.file_name() != Some(OsStr::new(id.as_str()))
    {
        return None;
    }
    let relative = canon_hint.strip_prefix(&canon_base).ok()?;
    if !has_valid_session_rel_structure(relative, id, recycled) {
        return None;
    }
    let resolved = projects_base.join(relative);
    resolved.is_dir().then_some(resolved)
}

fn has_valid_session_rel_structure(rel: &Path, id: &SessionId, recycled: bool) -> bool {
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(name) => parts.push(name),
            _ => return false,
        }
    }
    if parts.len() < 3
        || parts[1] != OsStr::new("sessions")
        || is_session_metadata_dir(&parts[2].to_string_lossy())
        || parts.last().copied() != Some(OsStr::new(id.as_str()))
    {
        return false;
    }
    let mut idx = 3;
    let mut saw_recycled = false;
    while idx < parts.len() {
        if parts[idx] != OsStr::new("subagents") {
            return false;
        }
        idx += 1;
        if idx >= parts.len() {
            return false;
        }
        if parts[idx] == OsStr::new(".recycled") {
            if !recycled || saw_recycled {
                return false;
            }
            saw_recycled = true;
            idx += 1;
        }
        if idx + 2 > parts.len() {
            return false;
        }
        let extension = parts[idx];
        let child = parts[idx + 1];
        if extension == OsStr::new(".recycled") || is_session_metadata_dir(&child.to_string_lossy())
        {
            return false;
        }
        idx += 2;
    }
    saw_recycled == recycled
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
            let _ = write!(&mut encoded, "%{byte:02X}");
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

    async fn find_indexed_session_dir(
        &self,
        id: &SessionId,
        recycled: bool,
        task_name: &'static str,
        fallback: fn(&Path, &SessionId) -> Option<PathBuf>,
    ) -> Option<PathBuf> {
        let projects_base = self.projects_base.clone();
        let index = std::sync::Arc::clone(&self.index);
        let id = id.clone();
        match tokio::task::spawn_blocking(move || {
            if let Some(hint) = index.lookup_dir(&id, recycled) {
                if let Some(validated) =
                    validate_indexed_session_dir(&projects_base, &hint, &id, recycled)
                {
                    return Some(validated);
                }
                tracing::warn!(
                    session_id = %id,
                    hint = %hint.display(),
                    recycled,
                    "ignoring invalid session directory hint from sqlite index; falling back to \
                     disk scan"
                );
            }
            fallback(&projects_base, &id)
        })
        .await
        {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(%error, "{task_name} blocking task failed");
                None
            },
        }
    }

    /// 新建会话前的查重检查：优先命中内存与 SQLite 索引，索引权威时仅扫描各项目根会话目录
    /// (`O(P)`)，避免每次创建会话都对全量既有会话执行 `subagents/` 递归遍历。
    pub(super) async fn session_exists_for_create(&self, id: &SessionId) -> bool {
        if self.sessions.read().contains_key(id) {
            return true;
        }
        let projects_base = self.projects_base.clone();
        let index = std::sync::Arc::clone(&self.index);
        let id = id.clone();
        match tokio::task::spawn_blocking(move || match index.lookup_dir_for_create(&id) {
            DirLookup::Found(hint) => {
                if validate_indexed_session_dir(&projects_base, &hint, &id, false).is_some() {
                    true
                } else {
                    find_session_dir_blocking(&projects_base, &id).is_some()
                }
            },
            DirLookup::MissAuthoritative => {
                find_root_session_dir_blocking(&projects_base, &id).is_some()
            },
            DirLookup::MissIncomplete => find_session_dir_blocking(&projects_base, &id).is_some(),
        })
        .await
        {
            Ok(exists) => exists,
            Err(error) => {
                tracing::warn!(%error, "session create existence check blocking task failed");
                false
            },
        }
    }

    /// 在所有项目目录中查找指定会话的目录。
    ///
    /// 优先查内存缓存，再查 SQLite 路径提示并二次校验磁盘目录，最后回退到磁盘扫描。
    pub(super) async fn find_session_dir(&self, id: &SessionId) -> Option<PathBuf> {
        if let Some(meta) = self.sessions.read().get(id).cloned() {
            return Some(meta.dir.clone());
        }
        self.find_indexed_session_dir(id, false, "session dir scan", find_session_dir_blocking)
            .await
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
        self.find_indexed_session_dir(
            id,
            true,
            "recycled session dir scan",
            find_recycled_session_dir_blocking,
        )
        .await
    }

    async fn list_session_locations(
        &self,
        root_only: bool,
    ) -> Result<BTreeMap<SessionId, PathBuf>, StorageError> {
        let locations: BTreeMap<SessionId, PathBuf> = self
            .sessions
            .read()
            .iter()
            .filter(|(_, meta)| !root_only || !is_subagent_dir(&meta.dir, &self.projects_base))
            .map(|(id, meta)| (id.clone(), meta.dir.clone()))
            .collect();
        let projects_base = self.projects_base.clone();
        let task_name = if root_only {
            "root session scan"
        } else {
            "all session scan"
        };
        spawn_blocking_storage(task_name, move || {
            if root_only {
                Ok(collect_root_session_locations_blocking(
                    &projects_base,
                    locations,
                ))
            } else {
                list_all_session_locations_blocking(&projects_base, locations)
            }
        })
        .await
    }

    /// 列出根会话的 id → 目录映射,合并内存缓存与磁盘扫描,不打开任何文件。
    ///
    /// 子 agent 会话存放在 `subagents/<extension>/<child>/`，由 `find_session_dir` 按需解析，
    /// 不出现在根会话列表中。磁盘扫描容错:不可读的项目目录被跳过。
    pub(super) async fn list_root_session_locations(
        &self,
    ) -> Result<BTreeMap<SessionId, PathBuf>, StorageError> {
        self.list_session_locations(true).await
    }

    /// Scans active root and nested subagent session directories without opening logs.
    pub(super) async fn list_all_session_locations(
        &self,
    ) -> Result<BTreeMap<SessionId, PathBuf>, StorageError> {
        self.list_session_locations(false).await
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

/// 判断 `projects_base` 下是否已存在任意会话目录（遇到首个或读取错误时保守返回 `true`）。
pub(super) fn has_any_session_dir(projects_base: &Path) -> bool {
    let Ok(roots) = all_session_roots_strict_blocking(projects_base) else {
        return true;
    };
    for root in roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            return true;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return true;
            };
            let Ok(file_type) = entry.file_type() else {
                return true;
            };
            if file_type.is_dir() && !is_session_metadata_dir(&entry.file_name().to_string_lossy())
            {
                return true;
            }
        }
    }
    false
}

fn find_root_session_dir_blocking(projects_base: &Path, id: &SessionId) -> Option<PathBuf> {
    for root in all_session_roots_blocking(projects_base) {
        let dir = root.join(id.as_str());
        if dir.is_dir() {
            return Some(dir);
        }
    }
    None
}

pub(super) fn find_session_dir_blocking(projects_base: &Path, id: &SessionId) -> Option<PathBuf> {
    let roots = all_session_roots_blocking(projects_base);
    // 先按 O(P) 直接检查全部项目根目录，避免查找靠后项目的根会话时先遍历前面项目的 subagents 子树。
    for root in &roots {
        let dir = root.join(id.as_str());
        if dir.is_dir() {
            return Some(dir);
        }
    }
    for root in &roots {
        if let Some(found) = search_subagents_tree_blocking(root, id) {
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
            if !entry.file_type().is_ok_and(|t| t.is_dir())
                || is_session_metadata_dir(&entry.file_name().to_string_lossy())
            {
                continue;
            }
            let Ok(extension_entries) = std::fs::read_dir(entry.path().join("subagents")) else {
                continue;
            };
            for extension_entry in extension_entries.flatten() {
                if extension_entry.file_name() == ".recycled"
                    || !extension_entry.file_type().is_ok_and(|t| t.is_dir())
                {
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
