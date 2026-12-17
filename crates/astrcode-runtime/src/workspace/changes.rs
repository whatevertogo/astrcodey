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
    MAX_WORKSPACE_FILE_BYTES, WorkspaceError, normalize_rel_display,
    resolve_existing_workspace_path,
};

const GIT_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_GIT_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_GIT_STDERR_BYTES: usize = 16 * 1024;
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

async fn read_stdout_bounded<R>(mut stdout: R, max_bytes: usize) -> Result<Vec<u8>, GitCommandError>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt as _;

    let mut out = Vec::new();
    let mut buf = [0u8; 8 * 1024];
    loop {
        let n = stdout.read(&mut buf).await.map_err(GitCommandError::Io)?;
        if n == 0 {
            return Ok(out);
        }
        if out.len().saturating_add(n) > max_bytes {
            return Err(GitCommandError::OutputTooLarge);
        }
        out.extend_from_slice(&buf[..n]);
    }
}

async fn read_stderr_capped<R>(mut stderr: R, max_bytes: usize) -> Result<Vec<u8>, GitCommandError>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt as _;

    let mut out = Vec::new();
    let mut buf = [0u8; 4 * 1024];
    loop {
        let n = stderr.read(&mut buf).await.map_err(GitCommandError::Io)?;
        if n == 0 {
            return Ok(out);
        }
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining > 0 {
            out.extend_from_slice(&buf[..n.min(remaining)]);
        }
    }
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
    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            GitCommandError::NotInstalled
        } else {
            GitCommandError::Io(err)
        }
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| GitCommandError::Io(std::io::Error::other("git stdout pipe unavailable")))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| GitCommandError::Io(std::io::Error::other("git stderr pipe unavailable")))?;

    let (status, stdout_bytes, stderr_bytes) = tokio::time::timeout(GIT_TIMEOUT, async {
        let (stdout_bytes, stderr_bytes) = match tokio::try_join!(
            read_stdout_bounded(stdout, MAX_GIT_OUTPUT_BYTES),
            read_stderr_capped(stderr, MAX_GIT_STDERR_BYTES),
        ) {
            Ok(pair) => pair,
            Err(err) => {
                let _ = child.kill().await;
                return Err(err);
            },
        };
        let status = child.wait().await.map_err(GitCommandError::Io)?;
        Ok((status, stdout_bytes, stderr_bytes))
    })
    .await
    .map_err(|_| GitCommandError::Timeout)??;

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        return Err(GitCommandError::NonZero {
            code: status.code(),
            stderr: utf8_prefix(&stderr, 256).to_owned(),
        });
    }
    Ok(stdout_bytes)
}

/// Detect whether `root` lives inside a Git work tree and return its repo-relative directory
/// prefix (empty string at repo root, `"sub/dir/"` inside a subdirectory).
///
/// Only returns `Ok(None)` when `root` is not a Git work tree or `git` is unavailable; real
/// failures such as timeouts propagate as typed [`WorkspaceError`] instead of silently falling
/// back.
async fn detect_git_repo_prefix(root: &Path) -> Result<Option<String>, WorkspaceError> {
    let root_owned = root.to_path_buf();
    let has_git_marker = tokio::task::spawn_blocking(move || {
        root_owned.ancestors().any(|dir| dir.join(".git").exists())
    })
    .await
    .map_err(|err| WorkspaceError::Internal(err.to_string()))?;
    if !has_git_marker {
        return Ok(None);
    }
    let out = match run_git(
        root,
        &["rev-parse", "--is-inside-work-tree", "--show-prefix"],
    )
    .await
    {
        Ok(out) => out,
        Err(GitCommandError::NotInstalled) | Err(GitCommandError::NonZero { .. }) => {
            return Ok(None);
        },
        Err(err) => return Err(err.into()),
    };
    let text = String::from_utf8_lossy(&out);
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("true") {
        return Ok(None);
    }
    let raw_prefix = lines.next().unwrap_or("");
    let trimmed = raw_prefix.trim().replace('\\', "/");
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
    let (status_res, head_diff_res) = tokio::join!(
        run_git(
            root,
            &["status", "--porcelain=v1", "-z", "-uall", "--", "."],
        ),
        run_git(
            root,
            &["diff", "--numstat", "-z", "--relative", "HEAD", "--", "."],
        ),
    );
    let status_bytes = status_res?;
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

    let numstat_bytes = match head_diff_res {
        Ok(bytes) => bytes,
        Err(GitCommandError::NonZero { .. }) if !has_git_head(root).await? => {
            run_git(
                root,
                &[
                    "diff",
                    "--numstat",
                    "-z",
                    "--relative",
                    "--cached",
                    "--",
                    ".",
                ],
            )
            .await?
        },
        Err(err) => return Err(err.into()),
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
    let size_text = String::from_utf8_lossy(&size_bytes);
    let size = size_text.trim().parse::<u64>().map_err(|error| {
        WorkspaceError::Internal(format!(
            "invalid git blob size for `{spec}` ({:?}): {error}",
            size_text.trim()
        ))
    })?;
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
        match run_git(root, &["diff", "--no-color", "HEAD", "--", rel_path]).await {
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
    let mut iter = raw.split(|&b| b == 0);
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
            let orig = iter.next().map(|b| {
                String::from_utf8_lossy(b)
                    .replace('\\', "/")
                    .trim_start_matches("./")
                    .to_owned()
            });
            (WorkspaceChangeStatus::Renamed, orig)
        } else if x == 'C' || y == 'C' {
            let orig = iter.next().map(|b| {
                String::from_utf8_lossy(b)
                    .replace('\\', "/")
                    .trim_start_matches("./")
                    .to_owned()
            });
            (WorkspaceChangeStatus::Added, orig)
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

fn parse_numstat_counts(ins: &str, del: &str, path: &str) -> Option<(usize, usize, bool)> {
    if ins == "-" || del == "-" {
        return Some((0, 0, true));
    }
    match (ins.parse::<usize>(), del.parse::<usize>()) {
        (Ok(insertions), Ok(deletions)) => Some((insertions, deletions, false)),
        _ => {
            tracing::warn!(%ins, %del, %path, "ignoring malformed git numstat counts");
            None
        },
    }
}

fn collapse_slashes(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut prev_slash = false;
    for ch in path.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push(ch);
                prev_slash = true;
            }
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    out.trim_start_matches('/')
        .trim_start_matches("./")
        .to_owned()
}

fn normalize_numstat_rename_path(path: &str) -> String {
    let normalized = if let (Some(open), Some(close)) = (path.find('{'), path.rfind('}'))
        && open < close
        && let Some((_, new_part)) = path[open + 1..close].split_once(" => ")
    {
        format!("{}{}{}", &path[..open], new_part, &path[close + 1..]).replace('\\', "/")
    } else if let Some((_, new_path)) = path.split_once(" => ") {
        new_path.replace('\\', "/")
    } else {
        path.replace('\\', "/")
    };
    collapse_slashes(&normalized)
}

fn parse_numstat(raw: &[u8]) -> HashMap<String, (usize, usize, bool)> {
    let mut map = HashMap::new();
    if raw.contains(&0) {
        let mut iter = raw.split(|&b| b == 0);
        while let Some(chunk) = iter.next() {
            if chunk.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(chunk);
            let mut parts = text.splitn(3, '\t');
            let (Some(ins), Some(del), Some(path_field)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let raw_path = if path_field.is_empty() {
                // `git diff --numstat -z` encodes renames/copies as
                // `<ins>\t<del>\t\0<old>\0<new>\0`.
                let _old = iter.next();
                let Some(new_bytes) = iter.next() else {
                    continue;
                };
                String::from_utf8_lossy(new_bytes).into_owned()
            } else {
                path_field.to_owned()
            };
            let normalized = collapse_slashes(&raw_path.replace('\\', "/"));
            if !normalized.is_empty()
                && let Some(counts) = parse_numstat_counts(ins, del, &normalized)
            {
                map.insert(normalized, counts);
            }
        }
        return map;
    }

    let text = String::from_utf8_lossy(raw);
    for line in text.lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(ins), Some(del), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let normalized = normalize_numstat_rename_path(path);
        if !normalized.is_empty()
            && let Some(counts) = parse_numstat_counts(ins, del, &normalized)
        {
            map.insert(normalized, counts);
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
    (text.lines().count(), 0, false)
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

fn is_mutating_file_tool(tool_name: &str) -> bool {
    matches!(tool_name, "write" | "edit" | "patch")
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
                call_id,
                outcome,
                result,
            } => {
                let Some(tool_name) = tool_names.get(&call_id.to_string()) else {
                    continue;
                };
                if !is_mutating_file_tool(tool_name) || outcome.settled_call_failed(result) {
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
                // Tool metadata omits line counts when a tool does not emit diff stats.
                let insertions = result
                    .metadata
                    .get("insertions")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| usize::try_from(v).ok())
                    .unwrap_or(0);
                let deletions = result
                    .metadata
                    .get("deletions")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| usize::try_from(v).ok())
                    .unwrap_or(0);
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

    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut latest_diff = String::new();
    let mut insertions = 0usize;
    let mut deletions = 0usize;
    let mut created = false;

    for stored in events {
        match &stored.payload {
            DurableEventPayload::ToolCallRequested {
                call_id, tool_name, ..
            } => {
                tool_names.insert(call_id.to_string(), tool_name.clone());
            },
            DurableEventPayload::ToolCallSettled {
                call_id,
                outcome,
                result,
            } => {
                let Some(tool_name) = tool_names.get(&call_id.to_string()) else {
                    continue;
                };
                if !is_mutating_file_tool(tool_name) || outcome.settled_call_failed(result) {
                    continue;
                }
                let Some(raw_path) = result.metadata.get("path").and_then(|v| v.as_str()) else {
                    continue;
                };
                if relative_to_root_if_possible(root, raw_path) != rel_path {
                    continue;
                }
                if let Some(diff_text) = result.metadata.get("diff").and_then(|v| v.as_str()) {
                    latest_diff = diff_text.to_owned();
                }
                if let Some(count) = result
                    .metadata
                    .get("insertions")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| usize::try_from(v).ok())
                {
                    insertions = count;
                }
                if let Some(count) = result
                    .metadata
                    .get("deletions")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| usize::try_from(v).ok())
                {
                    deletions = count;
                }
                if result.metadata.get("created").and_then(|v| v.as_bool()) == Some(true) {
                    created = true;
                }
            },
            _ => {},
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

#[cfg(test)]
mod tests {
    use astrcode_core::{
        event::{DurableEvent, ToolCallOutcome},
        tool::ToolResult,
        types::ToolCallId,
    };
    use astrcode_storage::in_memory::InMemoryEventStore;

    use super::*;

    #[test]
    fn parse_porcelain_z_consumes_copied_and_renamed_origin_paths() {
        let raw = b"C  src/copied.rs\0src/orig.rs\0R  src/renamed.rs\0src/old.rs\0M  src/next.rs\0?? src/new.rs\0";
        let entries = parse_porcelain_z(raw);
        assert_eq!(entries.len(), 4);

        assert_eq!(entries[0].path, "src/copied.rs");
        assert_eq!(entries[0].old_path.as_deref(), Some("src/orig.rs"));
        assert_eq!(entries[0].status, WorkspaceChangeStatus::Added);

        assert_eq!(entries[1].path, "src/renamed.rs");
        assert_eq!(entries[1].old_path.as_deref(), Some("src/old.rs"));
        assert_eq!(entries[1].status, WorkspaceChangeStatus::Renamed);

        assert_eq!(entries[2].path, "src/next.rs");
        assert_eq!(entries[2].old_path, None);
        assert_eq!(entries[2].status, WorkspaceChangeStatus::Modified);

        assert_eq!(entries[3].path, "src/new.rs");
        assert_eq!(entries[3].status, WorkspaceChangeStatus::Untracked);
    }

    #[test]
    fn parse_numstat_handles_z_and_text_renames_and_skips_malformed_counts() {
        let z_raw = b"10\t2\tsrc/main.rs\x004\t1\t\x00src/old.rs\x00src/new.rs\x00-\t-\tassets/logo.png\x00bad\t1\tsrc/corrupt.rs\x00";
        let z_stats = parse_numstat(z_raw);
        assert_eq!(z_stats.get("src/main.rs"), Some(&(10, 2, false)));
        assert_eq!(z_stats.get("src/new.rs"), Some(&(4, 1, false)));
        assert_eq!(z_stats.get("assets/logo.png"), Some(&(0, 0, true)));
        assert!(!z_stats.contains_key("src/corrupt.rs"));

        let text_raw = concat!(
            "3\t1\told.rs => new.rs\n",
            "5\t2\tsrc/{old => new}/lib.rs\n",
            "2\t0\tsrc/{ => sub}/mod.rs\n",
            "0\t4\tsrc/{old => }/flat.rs\n",
            "1\t1\t{old => }/root.rs\n",
            "NaN\t2\tbad.rs\n",
        );
        let text_stats = parse_numstat(text_raw.as_bytes());
        assert_eq!(text_stats.get("new.rs"), Some(&(3, 1, false)));
        assert_eq!(text_stats.get("src/new/lib.rs"), Some(&(5, 2, false)));
        assert_eq!(text_stats.get("src/sub/mod.rs"), Some(&(2, 0, false)));
        assert_eq!(text_stats.get("src/flat.rs"), Some(&(0, 4, false)));
        assert_eq!(text_stats.get("root.rs"), Some(&(1, 1, false)));
        assert!(!text_stats.contains_key("bad.rs"));
    }

    #[tokio::test]
    async fn read_stdout_bounded_rejects_oversized_stream() {
        let payload = vec![b'x'; 256];
        let ok = read_stdout_bounded(std::io::Cursor::new(payload.clone()), 256)
            .await
            .unwrap();
        assert_eq!(ok.len(), 256);

        let err = read_stdout_bounded(std::io::Cursor::new(payload), 128)
            .await
            .unwrap_err();
        assert!(matches!(err, GitCommandError::OutputTooLarge));
    }

    #[tokio::test]
    async fn session_file_diff_fallback_filters_non_mutating_and_failed_tools() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("note.txt"), "updated\n").unwrap();

        let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
        let session_id = SessionId::from("diff-fallback-session");
        store
            .create_session(crate::test_support::session_started_event_for_test(
                session_id.clone(),
                root.to_string_lossy(),
                "mock",
            ))
            .await
            .unwrap();

        let calls = [
            (
                "call-edit-ok",
                "edit",
                ToolCallOutcome::Completed,
                ToolResult::success("edited").with_metadata(BTreeMap::from([
                    ("path".into(), serde_json::json!("note.txt")),
                    ("diff".into(), serde_json::json!("+updated\n")),
                    ("insertions".into(), serde_json::json!(3)),
                    ("deletions".into(), serde_json::json!(1)),
                ])),
            ),
            (
                "call-read",
                "read",
                ToolCallOutcome::Completed,
                ToolResult::success("read").with_metadata(BTreeMap::from([
                    ("path".into(), serde_json::json!("note.txt")),
                    ("diff".into(), serde_json::json!("non-mutating-pollution")),
                    ("insertions".into(), serde_json::json!(99)),
                    ("deletions".into(), serde_json::json!(99)),
                    ("created".into(), serde_json::json!(true)),
                ])),
            ),
            (
                "call-edit-fail",
                "edit",
                ToolCallOutcome::Failed,
                ToolResult::error("failed").with_metadata(BTreeMap::from([
                    ("path".into(), serde_json::json!("note.txt")),
                    ("diff".into(), serde_json::json!("failed-edit-pollution")),
                    ("insertions".into(), serde_json::json!(77)),
                    ("deletions".into(), serde_json::json!(77)),
                    ("created".into(), serde_json::json!(true)),
                ])),
            ),
        ];

        for (call_id, tool_name, outcome, result) in calls {
            store
                .append_events(vec![
                    DurableEvent::session(
                        session_id.clone(),
                        DurableEventPayload::ToolCallRequested {
                            provider_call_id: call_id.into(),
                            call_id: ToolCallId::new(call_id),
                            tool_name: tool_name.into(),
                            arguments: "{}".into(),
                        },
                    ),
                    DurableEvent::session(
                        session_id.clone(),
                        DurableEventPayload::ToolCallSettled {
                            call_id: ToolCallId::new(call_id),
                            outcome,
                            result,
                        },
                    ),
                ])
                .await
                .unwrap();
        }

        let diff = session_file_diff_fallback(root, &session_id, "note.txt", &store)
            .await
            .unwrap();
        assert_eq!(diff.unified_diff, "+updated\n");
        assert_eq!(diff.insertions, 3);
        assert_eq!(diff.deletions, 1);
        assert_eq!(diff.status, WorkspaceChangeStatus::Modified);
    }

    #[tokio::test]
    #[ignore = "release performance benchmark; run with --release -- --ignored --nocapture"]
    async fn bench_git_workspace_changes() {
        use std::{hint::black_box, time::Instant};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .status()
                .expect("git command");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "bench@example.com"]);
        run(&["config", "user.name", "Bench"]);
        for i in 0..20 {
            std::fs::write(
                root.join(format!("file_{i:02}.rs")),
                format!("fn f_{i}() {{}}\n"),
            )
            .unwrap();
        }
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);
        for i in 0..5 {
            std::fs::write(
                root.join(format!("file_{i:02}.rs")),
                format!("fn f_{i}() {{ let x = 1; }}\n"),
            )
            .unwrap();
        }
        std::fs::write(root.join("new_file.rs"), "pub fn added() {}\n").unwrap();

        let store: Arc<dyn SessionStore> = Arc::new(InMemoryEventStore::new());
        let session_id = SessionId::from("git-bench");
        // Warmup
        let _ = list_changes(root, &session_id, &store).await.unwrap();

        let mut samples = Vec::with_capacity(9);
        for _ in 0..9 {
            let start = Instant::now();
            let snap = list_changes(root, &session_id, &store).await.unwrap();
            black_box(snap.files.len());
            samples.push(start.elapsed().as_secs_f64() * 1e3);
        }
        samples.sort_by(f64::total_cmp);
        println!(
            "BENCH runtime/git_workspace_changes: median={:.2} ms",
            samples[samples.len() / 2]
        );
    }
}
