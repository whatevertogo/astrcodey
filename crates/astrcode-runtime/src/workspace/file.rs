use std::path::Path;

use astrcode_core::hostpaths::write_file_atomic;

use super::{
    MAX_WORKSPACE_FILE_BYTES, WorkspaceError, compute_etag, resolve_existing_workspace_path,
};

const BINARY_PROBE_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceFileContent {
    pub path: String,
    pub content: String,
    pub etag: String,
    pub bytes: u64,
    pub total_lines: usize,
    pub is_binary: bool,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceWriteResult {
    pub path: String,
    pub etag: String,
    pub bytes: u64,
    pub total_lines: usize,
}

pub(super) fn read_file_blocking(
    root: &Path,
    relative_path: &str,
) -> Result<WorkspaceFileContent, WorkspaceError> {
    let (resolved, rel_str) = resolve_existing_workspace_path(root, relative_path)?;
    let meta = std::fs::metadata(&resolved)?;
    if !meta.is_file() {
        return Err(WorkspaceError::NotAFile(rel_str));
    }
    let raw = std::fs::read(&resolved)?;
    let bytes = raw.len() as u64;
    let etag = compute_etag(&raw);

    let probe_len = raw.len().min(BINARY_PROBE_BYTES);
    if raw[..probe_len].contains(&0) {
        return Ok(WorkspaceFileContent {
            path: rel_str,
            content: String::new(),
            etag,
            bytes,
            total_lines: 0,
            is_binary: true,
            truncated: false,
        });
    }

    let (slice, truncated) = if raw.len() > MAX_WORKSPACE_FILE_BYTES {
        (&raw[..MAX_WORKSPACE_FILE_BYTES], true)
    } else {
        (raw.as_slice(), false)
    };
    let text = match std::str::from_utf8(slice) {
        Ok(valid) => valid.to_owned(),
        Err(_) => String::from_utf8_lossy(slice).into_owned(),
    };
    let total_lines = count_lines(&text);

    Ok(WorkspaceFileContent {
        path: rel_str,
        content: text,
        etag,
        bytes,
        total_lines,
        is_binary: false,
        truncated,
    })
}

pub(super) fn write_file_blocking(
    root: &Path,
    relative_path: &str,
    content: &str,
    expected_etag: Option<&str>,
) -> Result<WorkspaceWriteResult, WorkspaceError> {
    // Re-validate canonical workspace boundaries immediately prior to destructive overwrite.
    let (resolved, rel_str) = resolve_existing_workspace_path(root, relative_path)?;
    let meta = std::fs::metadata(&resolved)?;
    if !meta.is_file() {
        return Err(WorkspaceError::NotAFile(rel_str));
    }

    if let Some(expected) = expected_etag {
        let current_bytes = std::fs::read(&resolved)?;
        let current_etag = compute_etag(&current_bytes);
        if current_etag != expected {
            return Err(WorkspaceError::Conflict { current_etag });
        }
    }

    write_file_atomic(&resolved, content)?;
    let new_bytes = content.as_bytes();
    let etag = compute_etag(new_bytes);
    Ok(WorkspaceWriteResult {
        path: rel_str,
        etag,
        bytes: new_bytes.len() as u64,
        total_lines: count_lines(content),
    })
}

pub(super) fn count_lines(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    text.lines().count()
}
