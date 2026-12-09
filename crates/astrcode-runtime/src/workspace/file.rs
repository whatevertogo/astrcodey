use std::path::Path;

use astrcode_core::hostpaths::{read_bounded_file_prefix, write_file_atomic};

use super::{
    MAX_WORKSPACE_FILE_BYTES, MAX_WORKSPACE_WRITE_BYTES, WorkspaceError, compute_etag,
    compute_file_etag_bounded, resolve_existing_workspace_path,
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
    let prefix = read_bounded_file_prefix(&resolved, MAX_WORKSPACE_FILE_BYTES)?;
    let bytes = prefix.total_bytes;
    let etag = if prefix.truncated {
        // Truncated files are read-only in the editor; skip hashing unbounded disk payloads.
        String::new()
    } else {
        compute_etag(&prefix.bytes)
    };

    let probe_len = prefix.bytes.len().min(BINARY_PROBE_BYTES);
    if prefix.bytes[..probe_len].contains(&0) {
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

    let text = match std::str::from_utf8(&prefix.bytes) {
        Ok(valid) => valid.to_owned(),
        Err(_) => String::from_utf8_lossy(&prefix.bytes).into_owned(),
    };
    let total_lines = count_lines(&text);

    Ok(WorkspaceFileContent {
        path: rel_str,
        content: text,
        etag,
        bytes,
        total_lines,
        is_binary: false,
        truncated: prefix.truncated,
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
        if meta.len() > MAX_WORKSPACE_WRITE_BYTES as u64 {
            return Err(WorkspaceError::TooLarge(format!(
                "existing file exceeds {MAX_WORKSPACE_WRITE_BYTES} byte limit"
            )));
        }
        let current_etag = compute_file_etag_bounded(&resolved, MAX_WORKSPACE_WRITE_BYTES)?;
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
