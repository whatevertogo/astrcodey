use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use astrcode_core::{
    event::DurableEventPayload, hostpaths::has_sensitive_path_component, types::SessionId,
};
use astrcode_storage::SessionStore;
use similar::TextDiff;
use tokio::process::Command;

use super::{
    MAX_WORKSPACE_FILE_BYTES, WorkspaceError, file::count_lines, normalize_rel_display,
    resolve_existing_workspace_path,
};

const GIT_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_GIT_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceChangeSource {
    Git,
    Session,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceChangeStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Untracked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceFileChange {
    pub path: String,
    pub old_path: Option<String>,
    pub status: WorkspaceChangeStatus,
    pub insertions: usize,
    pub deletions: usize,
    pub is_binary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceChangesSnapshot {
    pub source: WorkspaceChangeSource,
    pub files: Vec<WorkspaceFileChange>,
    pub total_insertions: usize,
    pub total_deletions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceFileDiff {
    pub path: String,
    pub old_path: Option<String>,
    pub status: WorkspaceChangeStatus,
    pub source: WorkspaceChangeSource,
    pub original_content: String,
    pub modified_content: String,
    pub unified_diff: String,
    pub insertions: usize,
    pub deletions: usize,
    pub is_binary: bool,
    pub truncated: bool,
}

pub(super) async fn list_changes(
    root: &Path,
    session_id: &SessionId,
    event_store: &Arc<dyn SessionStore>,
) -> Result<WorkspaceChangesSnapshot, WorkspaceError> {
    if let Some(snapshot) = try_git_changes(root).await {
        return Ok(snapshot);
    }
    session_changes_fallback(root, session_id, event_store).await
}

pub(super) async fn file_diff(
    root: &Path,
    session_id: &SessionId,
    relative_path: &str,
    event_store: &Arc<dyn SessionStore>,
) -> Result<WorkspaceFileDiff, WorkspaceError> {
    let trimmed = relative_path.trim().replace('\\', "/");
    let clean_rel = trimmed.trim_start_matches("./");
    if clean_rel.is_empty() || clean_rel.contains('\0') {
        return Err(WorkspaceError::InvalidPath("path must not be empty".into()));
    }
    astrcode_core::hostpaths::validate_relative_path_components(Path::new(clean_rel))?;
    if has_sensitive_path_component(Path::new(clean_rel)) {
        return Err(WorkspaceError::PermissionDenied(format!(
            "sensitive path `{clean_rel}` is not accessible"
        )));
    }

    if let Some(diff) = try_git_file_diff(root, clean_rel).await? {
        return Ok(diff);
    }
    session_file_diff_fallback(root, session_id, clean_rel, event_store).await
}

async fn run_git(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    // `astrcode-http-server` runs under the Windows GUI subsystem without an attached console;
    // suppress child console window allocation so background `git` probes never flash terminals.
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = tokio::time::timeout(GIT_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    if output.stdout.len() > MAX_GIT_OUTPUT_BYTES {
        return None;
    }
    Some(output.stdout)
}

async fn is_git_repo(root: &Path) -> bool {
    if !root.ancestors().any(|dir| dir.join(".git").exists()) {
        return false;
    }
    run_git(root, &["rev-parse", "--is-inside-work-tree"])
        .await
        .is_some_and(|out| out.starts_with(b"true"))
}

async fn has_git_head(root: &Path) -> bool {
    run_git(root, &["rev-parse", "--verify", "HEAD"])
        .await
        .is_some()
}

async fn try_git_changes(root: &Path) -> Option<WorkspaceChangesSnapshot> {
    if !is_git_repo(root).await {
        return None;
    }
    let status_bytes = run_git(root, &["status", "--porcelain=v1", "-z", "-uall"]).await?;
    let mut parsed = parse_porcelain_z(&status_bytes);

    let has_head = has_git_head(root).await;
    let numstat_bytes = if has_head {
        run_git(root, &["diff", "--numstat", "HEAD"]).await
    } else {
        run_git(root, &["diff", "--numstat", "--cached"]).await
    };
    let stats = numstat_bytes
        .as_deref()
        .map(parse_numstat)
        .unwrap_or_default();

    let mut files = Vec::new();
    let mut total_insertions = 0usize;
    let mut total_deletions = 0usize;

    for item in parsed.drain(..) {
        if has_sensitive_path_component(Path::new(&item.path)) {
            continue;
        }
        let (insertions, deletions, is_binary) = match item.status {
            WorkspaceChangeStatus::Untracked => count_untracked_file_lines(root, &item.path),
            _ => stats.get(&item.path).copied().unwrap_or((0, 0, false)),
        };
        total_insertions = total_insertions.saturating_add(insertions);
        total_deletions = total_deletions.saturating_add(deletions);
        files.push(WorkspaceFileChange {
            path: item.path,
            old_path: item.old_path,
            status: item.status,
            insertions,
            deletions,
            is_binary,
        });
    }

    files.sort_by(|a, b| a.path.cmp(&b.path));

    Some(WorkspaceChangesSnapshot {
        source: WorkspaceChangeSource::Git,
        files,
        total_insertions,
        total_deletions,
    })
}

async fn try_git_file_diff(
    root: &Path,
    rel_path: &str,
) -> Result<Option<WorkspaceFileDiff>, WorkspaceError> {
    if !is_git_repo(root).await {
        return Ok(None);
    }

    let has_head = has_git_head(root).await;
    let original_bytes = if has_head {
        let spec = format!("HEAD:{rel_path}");
        run_git(root, &["show", &spec]).await
    } else {
        None
    };

    let current_bytes = match resolve_existing_workspace_path(root, rel_path) {
        Ok((resolved, _)) => std::fs::read(&resolved).ok(),
        Err(WorkspaceError::NotFound(_)) => None,
        Err(err) => return Err(err),
    };

    let status = match (&original_bytes, &current_bytes) {
        (None, Some(_)) => WorkspaceChangeStatus::Untracked,
        (Some(_), None) => WorkspaceChangeStatus::Deleted,
        (Some(_), Some(_)) => WorkspaceChangeStatus::Modified,
        (None, None) => return Err(WorkspaceError::NotFound(rel_path.to_owned())),
    };

    let (original_content, orig_binary, orig_trunc) =
        decode_diff_bytes(original_bytes.as_deref().unwrap_or(&[]));
    let (modified_content, mod_binary, mod_trunc) =
        decode_diff_bytes(current_bytes.as_deref().unwrap_or(&[]));
    let is_binary = orig_binary || mod_binary;
    let truncated = orig_trunc || mod_trunc;

    let (unified_diff, insertions, deletions) = if is_binary {
        (String::new(), 0, 0)
    } else {
        compute_unified_diff(rel_path, &original_content, &modified_content)
    };

    Ok(Some(WorkspaceFileDiff {
        path: rel_path.to_owned(),
        old_path: None,
        status,
        source: WorkspaceChangeSource::Git,
        original_content,
        modified_content,
        unified_diff,
        insertions,
        deletions,
        is_binary,
        truncated,
    }))
}

struct PorcelainEntry {
    path: String,
    old_path: Option<String>,
    status: WorkspaceChangeStatus,
}

fn parse_porcelain_z(raw: &[u8]) -> Vec<PorcelainEntry> {
    let mut entries = Vec::new();
    let mut iter = raw.split(|&b| b == 0).peekable();
    while let Some(chunk) = iter.next() {
        if chunk.len() < 4 {
            continue;
        }
        let x = chunk[0] as char;
        let y = chunk[1] as char;
        if chunk[2] != b' ' {
            continue;
        }
        let path = String::from_utf8_lossy(&chunk[3..])
            .replace('\\', "/")
            .trim_start_matches("./")
            .to_owned();
        let (status, old_path) = if x == '?' && y == '?' {
            (WorkspaceChangeStatus::Untracked, None)
        } else if x == 'R' || y == 'R' {
            let orig = iter
                .next()
                .map(|b| String::from_utf8_lossy(b).replace('\\', "/"));
            (WorkspaceChangeStatus::Renamed, orig)
        } else if x == 'D' || y == 'D' {
            (WorkspaceChangeStatus::Deleted, None)
        } else if x == 'A' || y == 'A' {
            (WorkspaceChangeStatus::Added, None)
        } else {
            (WorkspaceChangeStatus::Modified, None)
        };
        if !path.is_empty() {
            entries.push(PorcelainEntry {
                path,
                old_path,
                status,
            });
        }
    }
    entries
}

fn parse_numstat(raw: &[u8]) -> HashMap<String, (usize, usize, bool)> {
    let mut map = HashMap::new();
    let text = String::from_utf8_lossy(raw);
    for line in text.lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(ins), Some(del), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let normalized = path.replace('\\', "/");
        if ins == "-" || del == "-" {
            map.insert(normalized, (0, 0, true));
        } else {
            let insertions = ins.parse::<usize>().unwrap_or(0);
            let deletions = del.parse::<usize>().unwrap_or(0);
            map.insert(normalized, (insertions, deletions, false));
        }
    }
    map
}

fn count_untracked_file_lines(root: &Path, rel_path: &str) -> (usize, usize, bool) {
    let Ok((resolved, _)) = resolve_existing_workspace_path(root, rel_path) else {
        return (0, 0, false);
    };
    let Ok(raw) = std::fs::read(&resolved) else {
        return (0, 0, false);
    };
    let probe = &raw[..raw.len().min(8 * 1024)];
    if probe.contains(&0) {
        return (0, 0, true);
    }
    let slice = &raw[..raw.len().min(MAX_WORKSPACE_FILE_BYTES)];
    let text = String::from_utf8_lossy(slice);
    (count_lines(&text), 0, false)
}

fn decode_diff_bytes(bytes: &[u8]) -> (String, bool, bool) {
    if bytes.is_empty() {
        return (String::new(), false, false);
    }
    let probe = &bytes[..bytes.len().min(8 * 1024)];
    if probe.contains(&0) {
        return (String::new(), true, false);
    }
    let (slice, truncated) = if bytes.len() > MAX_WORKSPACE_FILE_BYTES {
        (&bytes[..MAX_WORKSPACE_FILE_BYTES], true)
    } else {
        (bytes, false)
    };
    (
        String::from_utf8_lossy(slice).into_owned(),
        false,
        truncated,
    )
}

fn compute_unified_diff(rel_path: &str, original: &str, modified: &str) -> (String, usize, usize) {
    let diff = TextDiff::from_lines(original, modified);
    let mut insertions = 0usize;
    let mut deletions = 0usize;
    for change in diff.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => insertions += 1,
            similar::ChangeTag::Delete => deletions += 1,
            similar::ChangeTag::Equal => {},
        }
    }
    let unified = diff
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{rel_path}"), &format!("b/{rel_path}"))
        .to_string();
    (unified, insertions, deletions)
}

async fn session_changes_fallback(
    root: &Path,
    session_id: &SessionId,
    event_store: &Arc<dyn SessionStore>,
) -> Result<WorkspaceChangesSnapshot, WorkspaceError> {
    let events = event_store
        .replay_events(session_id)
        .await
        .map_err(|err| WorkspaceError::Internal(err.to_string()))?;

    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut by_path: BTreeMap<String, WorkspaceFileChange> = BTreeMap::new();

    for stored in events {
        match &stored.payload {
            DurableEventPayload::ToolCallRequested {
                call_id, tool_name, ..
            } => {
                tool_names.insert(call_id.to_string(), tool_name.clone());
            },
            DurableEventPayload::ToolCallSettled {
                call_id, result, ..
            } => {
                let Some(tool_name) = tool_names.get(&call_id.to_string()) else {
                    continue;
                };
                if !matches!(tool_name.as_str(), "write" | "edit" | "patch") || result.is_error {
                    continue;
                }
                let Some(raw_path) = result
                    .metadata
                    .get("path")
                    .and_then(|v| v.as_str())
                    .filter(|p| !p.is_empty())
                else {
                    continue;
                };
                let rel_path = relative_to_root_if_possible(root, raw_path);
                if has_sensitive_path_component(Path::new(&rel_path)) {
                    continue;
                }
                let created = result
                    .metadata
                    .get("created")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let insertions = result
                    .metadata
                    .get("insertions")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as usize;
                let deletions = result
                    .metadata
                    .get("deletions")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as usize;
                let entry = by_path
                    .entry(rel_path.clone())
                    .or_insert(WorkspaceFileChange {
                        path: rel_path,
                        old_path: None,
                        status: if created {
                            WorkspaceChangeStatus::Added
                        } else {
                            WorkspaceChangeStatus::Modified
                        },
                        insertions: 0,
                        deletions: 0,
                        is_binary: false,
                    });
                entry.insertions = entry.insertions.saturating_add(insertions);
                entry.deletions = entry.deletions.saturating_add(deletions);
            },
            _ => {},
        }
    }

    let files: Vec<WorkspaceFileChange> = by_path.into_values().collect();
    let total_insertions = files.iter().map(|f| f.insertions).sum();
    let total_deletions = files.iter().map(|f| f.deletions).sum();

    Ok(WorkspaceChangesSnapshot {
        source: WorkspaceChangeSource::Session,
        files,
        total_insertions,
        total_deletions,
    })
}

async fn session_file_diff_fallback(
    root: &Path,
    session_id: &SessionId,
    rel_path: &str,
    event_store: &Arc<dyn SessionStore>,
) -> Result<WorkspaceFileDiff, WorkspaceError> {
    let events = event_store
        .replay_events(session_id)
        .await
        .map_err(|err| WorkspaceError::Internal(err.to_string()))?;

    let mut latest_diff = String::new();
    let mut insertions = 0usize;
    let mut deletions = 0usize;
    let mut created = false;

    for stored in events {
        if let DurableEventPayload::ToolCallSettled { result, .. } = &stored.payload {
            let Some(raw_path) = result.metadata.get("path").and_then(|v| v.as_str()) else {
                continue;
            };
            if relative_to_root_if_possible(root, raw_path) != rel_path {
                continue;
            }
            if let Some(diff_text) = result.metadata.get("diff").and_then(|v| v.as_str()) {
                latest_diff = diff_text.to_owned();
            }
            insertions = result
                .metadata
                .get("insertions")
                .and_then(|v| v.as_u64())
                .unwrap_or(insertions as u64) as usize;
            deletions = result
                .metadata
                .get("deletions")
                .and_then(|v| v.as_u64())
                .unwrap_or(deletions as u64) as usize;
            if result.metadata.get("created").and_then(|v| v.as_bool()) == Some(true) {
                created = true;
            }
        }
    }

    let current_bytes = match resolve_existing_workspace_path(root, rel_path) {
        Ok((resolved, _)) => std::fs::read(&resolved).ok(),
        Err(WorkspaceError::NotFound(_)) => None,
        Err(err) => return Err(err),
    };
    let (modified_content, is_binary, truncated) =
        decode_diff_bytes(current_bytes.as_deref().unwrap_or(&[]));

    Ok(WorkspaceFileDiff {
        path: rel_path.to_owned(),
        old_path: None,
        status: if created {
            WorkspaceChangeStatus::Added
        } else {
            WorkspaceChangeStatus::Modified
        },
        source: WorkspaceChangeSource::Session,
        original_content: String::new(),
        modified_content,
        unified_diff: latest_diff,
        insertions,
        deletions,
        is_binary,
        truncated,
    })
}

fn relative_to_root_if_possible(root: &Path, raw: &str) -> String {
    let candidate = Path::new(raw);
    if let Ok(stripped) = candidate.strip_prefix(root) {
        return normalize_rel_display(stripped);
    }
    raw.replace('\\', "/").trim_start_matches("./").to_owned()
}
