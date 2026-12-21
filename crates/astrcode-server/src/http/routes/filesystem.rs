//! 本地目录浏览与新建目录 HTTP 路由。

use std::{
    collections::HashSet,
    path::{Component, Path, PathBuf},
};

use astrcode_core::{
    config::defaults::{strip_windows_verbatim_prefix, user_home_dir},
    hostpaths::expand_home_dir,
};
use astrcode_protocol::http::{
    CreateDirectoryRequest, CreateDirectoryResponseDto, DirectoryEntryDto, DirectoryRootDto,
    ListDirectoriesResponseDto,
};
use axum::{
    Json,
    extract::Query,
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use super::super::{bad_request_response, conflict_response, internal_error_response};

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::http) struct ListDirectoriesParams {
    path: Option<String>,
    show_hidden: Option<bool>,
}

pub(in crate::http) async fn list_directories(
    Query(params): Query<ListDirectoriesParams>,
) -> Response {
    let show_hidden = params.show_hidden.unwrap_or(false);
    let requested = match params
        .path
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .map(expand_home_dir)
    {
        Some(path) => path,
        None => default_browse_dir().await,
    };

    let canonical =
        match resolve_existing_directory(&requested, "invalid_directory", "directory").await {
            Ok(path) => path,
            Err(response) => return *response,
        };

    let current_path = display_path(&canonical);
    let parent_path = Path::new(&current_path)
        .parent()
        .map(display_path)
        .or_else(|| canonical.parent().map(display_path));

    let mut read_dir = match tokio::fs::read_dir(&canonical).await {
        Ok(dir) => dir,
        Err(error) => {
            return internal_error_response(
                "read_directory_failed",
                format!("failed to read `{current_path}`: {error}"),
            );
        },
    };

    let mut entries = Vec::new();
    let mut consecutive_errors = 0u8;
    loop {
        let entry = match read_dir.next_entry().await {
            Ok(Some(entry)) => {
                consecutive_errors = 0;
                entry
            },
            Ok(None) => break,
            Err(error) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                tracing::debug!(
                    path = %current_path,
                    %error,
                    "skipping unreadable directory entry"
                );
                if consecutive_errors >= 16 {
                    break;
                }
                continue;
            },
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let is_dir = match entry.file_type().await {
            Ok(ft) if ft.is_dir() => true,
            Ok(ft) if ft.is_symlink() => tokio::fs::metadata(entry.path())
                .await
                .is_ok_and(|target| target.is_dir()),
            _ => false,
        };
        if !is_dir {
            continue;
        }
        entries.push(DirectoryEntryDto {
            name,
            path: display_path(&entry.path()),
        });
    }

    entries.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });

    let roots = collect_directory_roots().await;

    Json(ListDirectoriesResponseDto {
        current_path,
        parent_path,
        entries,
        roots,
    })
    .into_response()
}

pub(in crate::http) async fn create_directory(
    Json(request): Json<CreateDirectoryRequest>,
) -> Response {
    let raw_parent = request.parent_path.trim();
    if raw_parent.is_empty() {
        return bad_request_response("invalid_parent_directory", "parentPath must not be empty");
    }
    let name = match validate_directory_name(&request.name) {
        Ok(name) => name,
        Err(message) => return bad_request_response("invalid_directory_name", message),
    };

    let parent_input = expand_home_dir(raw_parent);
    let canonical_parent = match resolve_existing_directory(
        &parent_input,
        "invalid_parent_directory",
        "parent directory",
    )
    .await
    {
        Ok(path) => path,
        Err(response) => return *response,
    };

    let target = canonical_parent.join(name);
    if let Err(error) = tokio::fs::create_dir(&target).await {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            return conflict_response(
                "directory_already_exists",
                format!("directory `{name}` already exists"),
            );
        }
        return internal_error_response(
            "create_directory_failed",
            format!("failed to create directory `{name}`: {error}"),
        );
    }

    Json(CreateDirectoryResponseDto {
        name: name.to_owned(),
        path: display_path(&target),
    })
    .into_response()
}

async fn resolve_existing_directory(
    path: &Path,
    error_code: &'static str,
    label: &str,
) -> Result<PathBuf, Box<Response>> {
    let meta = tokio::fs::metadata(path).await.map_err(|error| {
        Box::new(bad_request_response(
            error_code,
            format!(
                "{label} `{}` does not exist or cannot be accessed: {error}",
                display_path(path)
            ),
        ))
    })?;
    if !meta.is_dir() {
        return Err(Box::new(bad_request_response(
            error_code,
            format!("{label} `{}` is not a directory", display_path(path)),
        )));
    }
    tokio::fs::canonicalize(path).await.map_err(|error| {
        Box::new(bad_request_response(
            error_code,
            format!(
                "failed to resolve {label} `{}`: {error}",
                display_path(path)
            ),
        ))
    })
}

async fn default_browse_dir() -> PathBuf {
    if let Ok(cwd) = std::env::current_dir()
        && tokio::fs::metadata(&cwd)
            .await
            .is_ok_and(|meta| meta.is_dir())
    {
        return cwd;
    }
    user_home_dir()
}

fn display_path(path: &Path) -> String {
    strip_windows_verbatim_prefix(&path.to_string_lossy())
}

pub(in crate::http) async fn resolve_display_path(path: &Path) -> String {
    match tokio::fs::canonicalize(path).await {
        Ok(canonical) => display_path(&canonical),
        Err(_) => display_path(path),
    }
}

pub(in crate::http) async fn resolve_existing_workspace_directory(
    path: &Path,
) -> Result<String, Box<Response>> {
    let canonical =
        resolve_existing_directory(path, "invalid_workspace_dir", "workspace directory").await?;
    Ok(display_path(&canonical))
}

pub(in crate::http) async fn ensure_workspace_directory(
    path: &Path,
) -> Result<String, Box<Response>> {
    if let Ok(meta) = tokio::fs::metadata(path).await
        && !meta.is_dir()
    {
        return Err(Box::new(bad_request_response(
            "invalid_workspace_dir",
            format!("workspace path `{}` is not a directory", display_path(path)),
        )));
    }
    if let Err(error) = tokio::fs::create_dir_all(path).await {
        return Err(Box::new(bad_request_response(
            "invalid_workspace_dir",
            format!(
                "failed to prepare workspace directory `{}`: {error}",
                display_path(path)
            ),
        )));
    }
    match tokio::fs::canonicalize(path).await {
        Ok(canonical) => Ok(display_path(&canonical)),
        Err(error) => Err(Box::new(bad_request_response(
            "invalid_workspace_dir",
            format!(
                "failed to resolve workspace directory `{}`: {error}",
                display_path(path)
            ),
        ))),
    }
}

pub(in crate::http) fn is_same_workspace_dir(lhs: &str, rhs: &str) -> bool {
    let left = normalize_workspace_compare_key(lhs);
    let right = normalize_workspace_compare_key(rhs);
    if cfg!(windows) || (is_windows_style_path(&left) && is_windows_style_path(&right)) {
        left.eq_ignore_ascii_case(&right)
    } else {
        left == right
    }
}

fn normalize_workspace_compare_key(raw: &str) -> String {
    let stripped = strip_windows_verbatim_prefix(raw.trim());
    let mut normalized = stripped.replace('\\', "/");
    while normalized.len() > 1 && normalized.ends_with('/') {
        if normalized.len() == 3
            && normalized.as_bytes()[0].is_ascii_alphabetic()
            && normalized.as_bytes()[1] == b':'
        {
            break;
        }
        normalized.pop();
    }
    normalized
}

fn is_windows_style_path(normalized: &str) -> bool {
    let bytes = normalized.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || normalized.starts_with("//")
}

fn validate_directory_name(raw: &str) -> Result<&str, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err("directory name must not be empty, `.`, or `..`");
    }
    if trimmed
        .chars()
        .any(|ch| matches!(ch, '/' | '\\' | ':' | '\0'))
    {
        return Err("directory name must not contain `/`, `\\`, `:`, or NUL");
    }
    let mut components = Path::new(trimmed).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(trimmed),
        _ => Err("directory name must be a single folder name"),
    }
}

async fn collect_directory_roots() -> Vec<DirectoryRootDto> {
    match tokio::task::spawn_blocking(collect_directory_roots_blocking).await {
        Ok(roots) => roots,
        Err(error) => {
            tracing::warn!(%error, "directory root enumeration task failed");
            Vec::new()
        },
    }
}

fn collect_directory_roots_blocking() -> Vec<DirectoryRootDto> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();

    if let Ok(cwd) = std::env::current_dir() {
        push_root_if_dir_blocking(&mut roots, &mut seen, "当前目录", &cwd);
    }

    let home = user_home_dir();
    push_root_if_dir_blocking(&mut roots, &mut seen, "主目录", &home);
    push_root_if_dir_blocking(&mut roots, &mut seen, "桌面", &home.join("Desktop"));
    push_root_if_dir_blocking(&mut roots, &mut seen, "文档", &home.join("Documents"));

    #[cfg(windows)]
    {
        for letter in 'A'..='Z' {
            let drive = format!("{letter}:\\");
            let label = format!("{letter}:");
            push_root_if_dir_blocking(&mut roots, &mut seen, &label, Path::new(&drive));
        }
    }

    #[cfg(not(windows))]
    {
        push_root_if_dir_blocking(&mut roots, &mut seen, "/", Path::new("/"));
    }

    roots
}

fn push_root_if_dir_blocking(
    roots: &mut Vec<DirectoryRootDto>,
    seen: &mut HashSet<PathBuf>,
    label: &str,
    path: &Path,
) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !seen.insert(canonical.clone()) {
        return;
    }
    roots.push(DirectoryRootDto {
        label: label.to_owned(),
        path: display_path(&canonical),
    });
}

#[cfg(test)]
mod tests {
    use astrcode_protocol::http::{CreateDirectoryRequest, ListDirectoriesResponseDto};
    use axum::{
        Json,
        extract::Query,
        http::StatusCode,
        response::{IntoResponse, Response},
    };
    use http_body_util::BodyExt;

    use super::{
        ListDirectoriesParams, create_directory, display_path, list_directories,
        validate_directory_name,
    };

    async fn read_json<T: serde::de::DeserializeOwned>(response: Response) -> (StatusCode, T) {
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("collect body")
            .to_bytes();
        let value = serde_json::from_slice(&bytes).expect("decode json body");
        (status, value)
    }

    #[tokio::test]
    async fn list_directories_sorts_entries_and_filters_hidden_by_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("beta")).unwrap();
        std::fs::create_dir(dir.path().join("Alpha")).unwrap();
        std::fs::create_dir(dir.path().join(".hidden")).unwrap();
        std::fs::write(dir.path().join("plain-file.txt"), "hello").unwrap();

        let (status, body): (StatusCode, ListDirectoriesResponseDto) = read_json(
            list_directories(Query(ListDirectoriesParams {
                path: Some(dir.path().to_string_lossy().into_owned()),
                show_hidden: None,
            }))
            .await,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let names: Vec<&str> = body
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, vec!["Alpha", "beta"]);
        assert!(!body.roots.is_empty());

        let (status, body_with_hidden): (StatusCode, ListDirectoriesResponseDto) = read_json(
            list_directories(Query(ListDirectoriesParams {
                path: Some(dir.path().to_string_lossy().into_owned()),
                show_hidden: Some(true),
            }))
            .await,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let names: Vec<&str> = body_with_hidden
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, vec![".hidden", "Alpha", "beta"]);
    }

    #[tokio::test]
    async fn list_directories_uses_default_when_path_is_omitted() {
        let (status, body): (StatusCode, ListDirectoriesResponseDto) = read_json(
            list_directories(Query(ListDirectoriesParams {
                path: None,
                show_hidden: None,
            }))
            .await,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert!(!body.current_path.is_empty());
        assert!(!body.roots.is_empty());
    }

    #[tokio::test]
    async fn create_directory_creates_folder_validates_names_and_rejects_conflicts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let parent = display_path(dir.path());

        let ok_response = create_directory(Json(CreateDirectoryRequest {
            parent_path: parent.clone(),
            name: "my-new-project".into(),
        }))
        .await;
        assert_eq!(ok_response.status(), StatusCode::OK);
        assert!(dir.path().join("my-new-project").is_dir());

        let dup_response = create_directory(Json(CreateDirectoryRequest {
            parent_path: parent.clone(),
            name: "my-new-project".into(),
        }))
        .await;
        assert_eq!(dup_response.status(), StatusCode::CONFLICT);

        for invalid in ["", ".", "..", "../escape", r"a\b", "a/b", "bad:name"] {
            let resp = create_directory(Json(CreateDirectoryRequest {
                parent_path: parent.clone(),
                name: invalid.into(),
            }))
            .await
            .into_response();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for `{invalid}`"
            );
            assert!(validate_directory_name(invalid).is_err());
        }
    }
}
