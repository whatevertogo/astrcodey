//! Session 绑定工作区文件树、受控读写、搜索与 Diff Review HTTP 路由。

use astrcode_core::{hostpaths::expand_home_dir, types::SessionId};
use astrcode_protocol::http::{
    WorkspaceChangeSourceDto, WorkspaceChangeStatusDto, WorkspaceChangesResponseDto,
    WorkspaceFileChangeDto, WorkspaceFileDiffResponseDto, WorkspaceFileResponseDto,
    WorkspaceSearchItemDto, WorkspaceSearchResponseDto, WorkspaceTreeEntryDto,
    WorkspaceTreeEntryKindDto, WorkspaceTreeResponseDto, WriteWorkspaceFileRequest,
    WriteWorkspaceFileResponseDto,
};
use astrcode_runtime::workspace::{
    WorkspaceChangeSource, WorkspaceChangeStatus, WorkspaceError, WorkspaceSearchResult,
    WorkspaceTreeEntryKind,
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use super::super::{
    HttpState, bad_request_response, error_response, internal_error_response, not_found_response,
    session_read_error_response,
};

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::http) struct WorkspaceTreeParams {
    path: Option<String>,
    depth: Option<usize>,
    include_ignored: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::http) struct WorkspaceFileParams {
    path: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::http) struct WorkspaceSearchParams {
    q: Option<String>,
    limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::http) struct WorkingDirSearchParams {
    working_dir: Option<String>,
    q: Option<String>,
    limit: Option<usize>,
}

pub(in crate::http) async fn list_tree(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
    Query(params): Query<WorkspaceTreeParams>,
) -> Response {
    let sid = SessionId::from(session_id);
    let depth = params.depth.unwrap_or(1);
    let include_ignored = params.include_ignored.unwrap_or(false);
    match state
        .app
        .workspace()
        .list_tree(&sid, params.path.as_deref(), depth, include_ignored)
        .await
    {
        Ok(listing) => Json(WorkspaceTreeResponseDto {
            path: listing.path,
            entries: listing
                .entries
                .into_iter()
                .map(|entry| WorkspaceTreeEntryDto {
                    name: entry.name,
                    path: entry.path,
                    kind: match entry.kind {
                        WorkspaceTreeEntryKind::Directory => WorkspaceTreeEntryKindDto::Directory,
                        WorkspaceTreeEntryKind::File => WorkspaceTreeEntryKindDto::File,
                    },
                    size: entry.size,
                    has_children: entry.has_children,
                })
                .collect(),
            truncated: listing.truncated,
        })
        .into_response(),
        Err(error) => workspace_error_response(error),
    }
}

pub(in crate::http) async fn read_file(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
    Query(params): Query<WorkspaceFileParams>,
) -> Response {
    let sid = SessionId::from(session_id);
    match state.app.workspace().read_file(&sid, &params.path).await {
        Ok(file) => Json(WorkspaceFileResponseDto {
            path: file.path,
            content: file.content,
            etag: file.etag,
            bytes: file.bytes,
            total_lines: file.total_lines,
            is_binary: file.is_binary,
            truncated: file.truncated,
        })
        .into_response(),
        Err(error) => workspace_error_response(error),
    }
}

pub(in crate::http) async fn write_file(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
    Json(request): Json<WriteWorkspaceFileRequest>,
) -> Response {
    let sid = SessionId::from(session_id);
    match state
        .app
        .workspace()
        .write_file(&sid, &request.path, request.content, request.expected_etag)
        .await
    {
        Ok(saved) => Json(WriteWorkspaceFileResponseDto {
            path: saved.path,
            etag: saved.etag,
            bytes: saved.bytes,
            total_lines: saved.total_lines,
        })
        .into_response(),
        Err(error) => workspace_error_response(error),
    }
}

fn search_result_to_dto(result: WorkspaceSearchResult) -> WorkspaceSearchResponseDto {
    WorkspaceSearchResponseDto {
        items: result
            .items
            .into_iter()
            .map(|item| WorkspaceSearchItemDto {
                path: item.path,
                name: item.name,
            })
            .collect(),
        truncated: result.truncated,
    }
}

pub(in crate::http) async fn search_files(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
    Query(params): Query<WorkspaceSearchParams>,
) -> Response {
    let sid = SessionId::from(session_id);
    let query = params.q.unwrap_or_default();
    let limit = params.limit.unwrap_or(40);
    match state
        .app
        .workspace()
        .search_files(&sid, &query, limit)
        .await
    {
        Ok(result) => Json(search_result_to_dto(result)).into_response(),
        Err(error) => workspace_error_response(error),
    }
}

pub(in crate::http) async fn search_files_by_working_dir(
    State(state): State<HttpState>,
    Query(params): Query<WorkingDirSearchParams>,
) -> Response {
    let query = params.q.unwrap_or_default();
    let limit = params.limit.unwrap_or(40);
    let explicit_dir = params
        .working_dir
        .as_deref()
        .map(str::trim)
        .filter(|dir| !dir.is_empty());

    match explicit_dir {
        Some(raw) => {
            if raw.contains('\0') {
                return bad_request_response(
                    "invalid_workspace_path",
                    "workingDir must not contain NUL",
                );
            }
            let expanded = expand_home_dir(raw);
            match state
                .app
                .workspace()
                .search_files_in_dir(&expanded, &query, limit)
                .await
            {
                Ok(result) => Json(search_result_to_dto(result)).into_response(),
                Err(error) => workspace_error_response(error),
            }
        },
        None => {
            let default_dir = state
                .app
                .runtime()
                .config_manager()
                .read_effective()
                .workspace
                .default_workspace_dir
                .clone();
            match state
                .app
                .workspace()
                .search_files_in_dir(&default_dir, &query, limit)
                .await
            {
                Ok(result) => Json(search_result_to_dto(result)).into_response(),
                Err(WorkspaceError::NotFound(_)) => Json(WorkspaceSearchResponseDto {
                    items: Vec::new(),
                    truncated: false,
                })
                .into_response(),
                Err(error) => workspace_error_response(error),
            }
        },
    }
}

pub(in crate::http) async fn list_changes(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
) -> Response {
    let sid = SessionId::from(session_id);
    match state.app.workspace().list_changes(&sid).await {
        Ok(snapshot) => Json(WorkspaceChangesResponseDto {
            source: map_change_source(snapshot.source),
            files: snapshot
                .files
                .into_iter()
                .map(|file| WorkspaceFileChangeDto {
                    path: file.path,
                    old_path: file.old_path,
                    status: map_change_status(file.status),
                    insertions: file.insertions,
                    deletions: file.deletions,
                    is_binary: file.is_binary,
                })
                .collect(),
            total_insertions: snapshot.total_insertions,
            total_deletions: snapshot.total_deletions,
            truncated: snapshot.truncated,
        })
        .into_response(),
        Err(error) => workspace_error_response(error),
    }
}

pub(in crate::http) async fn file_diff(
    State(state): State<HttpState>,
    Path(session_id): Path<String>,
    Query(params): Query<WorkspaceFileParams>,
) -> Response {
    let sid = SessionId::from(session_id);
    match state.app.workspace().file_diff(&sid, &params.path).await {
        Ok(diff) => Json(WorkspaceFileDiffResponseDto {
            path: diff.path,
            old_path: diff.old_path,
            status: map_change_status(diff.status),
            source: map_change_source(diff.source),
            original_content: diff.original_content,
            modified_content: diff.modified_content,
            unified_diff: diff.unified_diff,
            insertions: diff.insertions,
            deletions: diff.deletions,
            is_binary: diff.is_binary,
            truncated: diff.truncated,
        })
        .into_response(),
        Err(error) => workspace_error_response(error),
    }
}

fn map_change_source(source: WorkspaceChangeSource) -> WorkspaceChangeSourceDto {
    match source {
        WorkspaceChangeSource::Git => WorkspaceChangeSourceDto::Git,
        WorkspaceChangeSource::Session => WorkspaceChangeSourceDto::Session,
    }
}

fn map_change_status(status: WorkspaceChangeStatus) -> WorkspaceChangeStatusDto {
    match status {
        WorkspaceChangeStatus::Added => WorkspaceChangeStatusDto::Added,
        WorkspaceChangeStatus::Modified => WorkspaceChangeStatusDto::Modified,
        WorkspaceChangeStatus::Deleted => WorkspaceChangeStatusDto::Deleted,
        WorkspaceChangeStatus::Renamed => WorkspaceChangeStatusDto::Renamed,
        WorkspaceChangeStatus::Untracked => WorkspaceChangeStatusDto::Untracked,
    }
}

fn workspace_error_response(error: WorkspaceError) -> Response {
    match error {
        WorkspaceError::SessionNotFound => {
            not_found_response("session_not_found", "Session not found")
        },
        WorkspaceError::InvalidPath(message) => {
            bad_request_response("invalid_workspace_path", message)
        },
        WorkspaceError::PermissionDenied(message) => {
            error_response(StatusCode::FORBIDDEN, "workspace_access_denied", message)
        },
        WorkspaceError::NotFound(message) => {
            not_found_response("workspace_path_not_found", message)
        },
        WorkspaceError::NotAFile(message) => bad_request_response("workspace_not_a_file", message),
        WorkspaceError::NotADirectory(message) => {
            bad_request_response("workspace_not_a_directory", message)
        },
        WorkspaceError::TooLarge(message) => error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "workspace_file_too_large",
            message,
        ),
        WorkspaceError::Conflict { current_etag } => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "code": "workspace_etag_conflict",
                "message": "文件在磁盘上已被更新，请先重载或对比后再保存",
                "currentEtag": current_etag,
            })),
        )
            .into_response(),
        WorkspaceError::Timeout => error_response(
            StatusCode::GATEWAY_TIMEOUT,
            "workspace_timeout",
            "Workspace operation timed out",
        ),
        WorkspaceError::Session(err) => session_read_error_response(err),
        WorkspaceError::Io(err) => internal_error_response("workspace_io_error", err),
        WorkspaceError::Internal(message) => {
            internal_error_response("workspace_internal_error", message)
        },
    }
}
