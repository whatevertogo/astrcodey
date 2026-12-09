use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use astrcode_core::{
    event::DurableEventPayload,
    hostpaths::{BoundedFilePrefix, has_sensitive_path_component, read_bounded_file_prefix},
    types::{SessionId, utf8_prefix},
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
const MAX_WORKSPACE_CHANGES_FILES: usize = 500;
const MAX_WORKSPACE_DIFF_TOTAL_BYTES: usize = MAX_WORKSPACE_FILE_BYTES;
const BINARY_PROBE_BYTES: usize = 8 * 1024;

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
    pub truncated: bool,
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

#[derive(Debug)]
enum GitCommandError {
    NotInstalled,
    Timeout,
    OutputTooLarge,
    NonZero { code: Option<i32>, stderr: String },
    Io(std::io::Error),
}

impl From<GitCommandError> for WorkspaceError {
    fn from(error: GitCommandError) -> Self {
        match error {
            GitCommandError::Timeout => Self::Timeout,
            GitCommandError::OutputTooLarge => Self::TooLarge(format!(
                "git command output exceeded {MAX_GIT_OUTPUT_BYTES} byte limit"
            )),
            GitCommandError::Io(err) => Self::Io(err),
            GitCommandError::NotInstalled => Self::Internal("git binary is not installed".into()),
            GitCommandError::NonZero { code, stderr } => Self::Internal(format!(
                "git command failed (exit {:?}): {}",
                code,
                stderr.trim()
            )),
        }
    }
}

enum HeadBlob {
    Absent,
    TooLarge,
    Bytes(Vec<u8>),
}

pub(super) async fn list_changes(
    root: &Path,
    session_id: &SessionId,
    event_store: &Arc<dyn SessionStore>,
) -> Result<WorkspaceChangesSnapshot, WorkspaceError> {
    if let Some(prefix) = detect_git_repo_prefix(root).await? {
        return git_changes(root, &prefix).await;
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

    if let Some(prefix) = detect_git_repo_prefix(root).await? {
        return git_file_diff(root, &prefix, clean_rel).await;
    }
    session_file_diff_fallback(root, session_id, clean_rel, event_store).await
}

async fn run_git(root: &Path, args: &[&str]) -> Result<Vec<u8>, GitCommandError> {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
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
        .map_err(|_| GitCommandError::Timeout)?
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                GitCommandError::NotInstalled
            } else {
                GitCommandError::Io(err)
            }
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GitCommandError::NonZero {
            code: output.status.code(),
            stderr: utf8_prefix(&stderr, 256).to_owned(),
        });
    }
    if output.stdout.len() > MAX_GIT_OUTPUT_BYTES {
        return Err(GitCommandError::OutputTooLarge);
    }
    Ok(output.stdout)
}

/// Detect whether `root` lives inside a Git work tree and return its repo-relative directory
/// prefix (empty string at repo root, `"sub/dir/"` inside a subdirectory).
///
/// Only returns `Ok(None)` when `root` is not a Git work tree or `git` is unavailable; real
/// failures such as timeouts propagate as typed [`WorkspaceError`] instead of silently falling
/// back.
async fn detect_git_repo_prefix(root: &Path) -> Result<Option<String>, WorkspaceError> {
    if !root.ancestors().any(|dir| dir.join(".git").exists()) {
        return Ok(None);
    }
    match run_git(root, &["rev-parse", "--is-inside-work-tree"]).await {
        Ok(out) if out.starts_with(b"true") => {},
        Ok(_) | Err(GitCommandError::NotInstalled) | Err(GitCommandError::NonZero { .. }) => {
            return Ok(None);
        },
        Err(err) => return Err(err.into()),
    }
    let prefix_bytes = run_git(root, &["rev-parse", "--show-prefix"]).await?;
    let raw = String::from_utf8_lossy(&prefix_bytes);
    let trimmed = raw.trim().replace('\\', "/");
    let prefix = if trimmed.is_empty() || trimmed == "." || trimmed == "./" {
        String::new()
    } else if trimmed.ends_with('/') {
        trimmed
    } else {
        format!("{trimmed}/")
    };
    Ok(Some(prefix))
}

async fn has_git_head(root: &Path) -> Result<bool, WorkspaceError> {
    match run_git(root, &["rev-parse", "--verify", "HEAD"]).await {
        Ok(_) => Ok(true),
        Err(GitCommandError::NonZero { .. }) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn strip_repo_prefix(path: &str, prefix: &str) -> Option<String> {
    if prefix.is_empty() {
        return Some(path.to_owned());
    }
    path.strip_prefix(prefix).map(str::to_owned)
}

async fn git_changes(
    root: &Path,
    prefix: &str,
) -> Result<WorkspaceChangesSnapshot, WorkspaceError> {
    let status_bytes = run_git(
        root,
        &["status", "--porcelain=v1", "-z", "-uall", "--", "."],
    )
    .await?;
    let mut parsed: Vec<PorcelainEntry> = parse_porcelain_z(&status_bytes)
        .into_iter()
        .filter_map(|mut item| {
            item.path = strip_repo_prefix(&item.path, prefix)?;
            item.old_path = item
                .old_path
                .and_then(|old| strip_repo_prefix(&old, prefix));
            if item.path.is_empty() || has_sensitive_path_component(Path::new(&item.path)) {
                return None;
            }
            Some(item)
        })
        .collect();
    parsed.sort_by(|a, b| a.path.cmp(&b.path));

    let truncated = parsed.len() > MAX_WORKSPACE_CHANGES_FILES;
    if truncated {
        parsed.truncate(MAX_WORKSPACE_CHANGES_FILES);
    }

    let has_head = has_git_head(root).await?;
    let numstat_bytes = if has_head {
        run_git(
            root,
            &["diff", "--numstat", "--relative", "HEAD", "--", "."],
        )
        .await?
    } else {
        run_git(
            root,
            &["diff", "--numstat", "--relative", "--cached", "--", "."],
        )
        .await?
    };
    let stats = parse_numstat(&numstat_bytes);

    let untracked_paths: Vec<String> = parsed
        .iter()
        .filter(|item| item.status == WorkspaceChangeStatus::Untracked)
        .map(|item| item.path.clone())
        .collect();
    let untracked_stats = if untracked_paths.is_empty() {
        HashMap::new()
    } else {
        let root_owned = root.to_path_buf();
        tokio::task::spawn_blocking(move || {
            untracked_paths
                .into_iter()
                .map(|path| {
                    let counts = count_untracked_file_lines_blocking(&root_owned, &path);
                    (path, counts)
                })
                .collect::<HashMap<_, _>>()
        })
        .await
        .map_err(|err| WorkspaceError::Internal(err.to_string()))?
    };

    let mut files = Vec::with_capacity(parsed.len());
    let mut total_insertions = 0usize;
    let mut total_deletions = 0usize;

    for item in parsed {
        let (insertions, deletions, is_binary) = match item.status {
            WorkspaceChangeStatus::Untracked => untracked_stats
                .get(&item.path)
                .copied()
                .unwrap_or((0, 0, false)),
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

    Ok(WorkspaceChangesSnapshot {
        source: WorkspaceChangeSource::Git,
        files,
        total_insertions,
        total_deletions,
        truncated,
    })
}

async fn read_head_blob(root: &Path, spec: &str) -> Result<HeadBlob, WorkspaceError> {
    let size_bytes = match run_git(root, &["cat-file", "-s", spec]).await {
        Ok(bytes) => bytes,
        Err(GitCommandError::NonZero { .. }) => return Ok(HeadBlob::Absent),
        Err(err) => return Err(err.into()),
    };
    let size = String::from_utf8_lossy(&size_bytes)
        .trim()
        .parse::<u64>()
        .unwrap_or(0);
    if size > MAX_WORKSPACE_FILE_BYTES as u64 {
        return Ok(HeadBlob::TooLarge);
    }
    match run_git(root, &["show", spec]).await {
        Ok(bytes) => Ok(HeadBlob::Bytes(bytes)),
        Err(GitCommandError::OutputTooLarge) => Ok(HeadBlob::TooLarge),
        Err(err) => Err(err.into()),
    }
}

async fn read_workspace_prefix_async(
    root: &Path,
    rel_path: &str,
) -> Result<Option<BoundedFilePrefix>, WorkspaceError> {
    let root_owned = root.to_path_buf();
    let rel_owned = rel_path.to_owned();
    tokio::task::spawn_blocking(move || {
        match resolve_existing_workspace_path(&root_owned, &rel_owned) {
            Ok((resolved, _)) => Ok(Some(read_bounded_file_prefix(
                &resolved,
                MAX_WORKSPACE_FILE_BYTES,
            )?)),
            Err(WorkspaceError::NotFound(_)) => Ok(None),
            Err(err) => Err(err),
        }
    })
    .await
    .map_err(|err| WorkspaceError::Internal(err.to_string()))?
}

async fn git_file_diff(
    root: &Path,
    prefix: &str,
    rel_path: &str,
) -> Result<WorkspaceFileDiff, WorkspaceError> {
    let has_head = has_git_head(root).await?;
    let head_blob = if has_head {
        let spec = format!("HEAD:{prefix}{rel_path}");
        read_head_blob(root, &spec).await?
    } else {
        HeadBlob::Absent
    };

    let current_prefix = read_workspace_prefix_async(root, rel_path).await?;

    let status = match (&head_blob, &current_prefix) {
        (HeadBlob::Absent, Some(_)) => WorkspaceChangeStatus::Untracked,
        (HeadBlob::Bytes(_) | HeadBlob::TooLarge, None) => WorkspaceChangeStatus::Deleted,
        (HeadBlob::Bytes(_) | HeadBlob::TooLarge, Some(_)) => WorkspaceChangeStatus::Modified,
        (HeadBlob::Absent, None) => return Err(WorkspaceError::NotFound(rel_path.to_owned())),
    };

    let (mut original_content, orig_binary, orig_trunc) = match &head_blob {
        HeadBlob::Absent => (String::new(), false, false),
        HeadBlob::TooLarge => (String::new(), false, true),
        HeadBlob::Bytes(bytes) => decode_diff_bytes(bytes, false),
    };
    let (mut modified_content, mod_binary, mod_trunc) = match &current_prefix {
        Some(prefix_data) => decode_diff_bytes(&prefix_data.bytes, prefix_data.truncated),
        None => (String::new(), false, false),
    };
    let is_binary = orig_binary || mod_binary;
    let mut truncated = orig_trunc || mod_trunc;

    let (mut unified_diff, insertions, deletions) = if is_binary {
        (String::new(), 0, 0)
    } else if orig_trunc {
        // Original blob exceeded the in-memory cap; request git's own bounded unified diff so the
        // caller still sees a real diff instead of comparing against an empty baseline.
        let pathspec = rel_path;
        match run_git(root, &["diff", "--no-color", "HEAD", "--", pathspec]).await {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                let (ins, del) = count_unified_diff_stats(&text);
                (text, ins, del)
            },
            Err(GitCommandError::OutputTooLarge) => (String::new(), 0, 0),
            Err(err) => return Err(err.into()),
        }
    } else {
        compute_unified_diff(rel_path, &original_content, &modified_content)
    };

    enforce_diff_payload_budget(
        &mut original_content,
        &mut modified_content,
        &mut unified_diff,
        &mut truncated,
    );

    Ok(WorkspaceFileDiff {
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
    })
}

fn enforce_diff_payload_budget(
    original_content: &mut String,
    modified_content: &mut String,
    unified_diff: &mut String,
    truncated: &mut bool,
) {
    let total = original_content
        .len()
        .saturating_add(modified_content.len())
        .saturating_add(unified_diff.len());
    if !*truncated && total <= MAX_WORKSPACE_DIFF_TOTAL_BYTES {
        return;
    }
    *truncated = true;
    if !unified_diff.is_empty() {
        original_content.clear();
        modified_content.clear();
        if unified_diff.len() > MAX_WORKSPACE_DIFF_TOTAL_BYTES {
            *unified_diff = utf8_prefix(unified_diff, MAX_WORKSPACE_DIFF_TOTAL_BYTES).to_owned();
        }
    } else {
        let half = MAX_WORKSPACE_DIFF_TOTAL_BYTES / 2;
        if original_content.len() > half {
            *original_content = utf8_prefix(original_content, half).to_owned();
        }
        if modified_content.len() > half {
            *modified_content = utf8_prefix(modified_content, half).to_owned();
        }
    }
}

fn count_unified_diff_stats(diff: &str) -> (usize, usize) {
    let mut insertions = 0usize;
    let mut deletions = 0usize;
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            insertions += 1;
        } else if line.starts_with('-') {
            deletions += 1;
        }
    }
    (insertions, deletions)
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

fn count_untracked_file_lines_blocking(root: &Path, rel_path: &str) -> (usize, usize, bool) {
    let Ok((resolved, _)) = resolve_existing_workspace_path(root, rel_path) else {
        return (0, 0, false);
    };
    let Ok(prefix) = read_bounded_file_prefix(&resolved, MAX_WORKSPACE_FILE_BYTES) else {
        return (0, 0, false);
    };
    let probe = &prefix.bytes[..prefix.bytes.len().min(BINARY_PROBE_BYTES)];
    if probe.contains(&0) {
        return (0, 0, true);
    }
    let text = String::from_utf8_lossy(&prefix.bytes);
    (count_lines(&text), 0, false)
}

fn decode_diff_bytes(bytes: &[u8], already_truncated: bool) -> (String, bool, bool) {
    if bytes.is_empty() {
        return (String::new(), false, already_truncated);
    }
    let probe = &bytes[..bytes.len().min(BINARY_PROBE_BYTES)];
    if probe.contains(&0) {
        return (String::new(), true, false);
    }
    let (slice, truncated) = if bytes.len() > MAX_WORKSPACE_FILE_BYTES {
        (&bytes[..MAX_WORKSPACE_FILE_BYTES], true)
    } else {
        (bytes, already_truncated)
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

    let mut files: Vec<WorkspaceFileChange> = by_path.into_values().collect();
    let truncated = files.len() > MAX_WORKSPACE_CHANGES_FILES;
    if truncated {
        files.truncate(MAX_WORKSPACE_CHANGES_FILES);
    }
    let total_insertions = files.iter().map(|f| f.insertions).sum();
    let total_deletions = files.iter().map(|f| f.deletions).sum();

    Ok(WorkspaceChangesSnapshot {
        source: WorkspaceChangeSource::Session,
        files,
        total_insertions,
        total_deletions,
        truncated,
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

    let current_prefix = read_workspace_prefix_async(root, rel_path).await?;
    let (mut modified_content, is_binary, mut truncated) = match &current_prefix {
        Some(prefix_data) => decode_diff_bytes(&prefix_data.bytes, prefix_data.truncated),
        None => (String::new(), false, false),
    };
    let mut original_content = String::new();
    enforce_diff_payload_budget(
        &mut original_content,
        &mut modified_content,
        &mut latest_diff,
        &mut truncated,
    );

    Ok(WorkspaceFileDiff {
        path: rel_path.to_owned(),
        old_path: None,
        status: if created {
            WorkspaceChangeStatus::Added
        } else {
            WorkspaceChangeStatus::Modified
        },
        source: WorkspaceChangeSource::Session,
        original_content,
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
