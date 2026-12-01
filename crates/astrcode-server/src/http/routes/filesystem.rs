//! 本地目录浏览与新建目录 HTTP 路由。

use std::{
    collections::HashSet,
    path::{Component, Path, PathBuf},
};

use astrcode_core::config::defaults::user_home_dir;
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
    let requested = params
        .path
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .map(resolve_input_path)
        .unwrap_or_else(default_browse_dir);

    let meta = match tokio::fs::metadata(&requested).await {
        Ok(meta) => meta,
        Err(error) => {
            return bad_request_response(
                "invalid_directory",
                format!(
                    "directory `{}` does not exist or cannot be accessed: {error}",
                    display_path(&requested)
                ),
            );
        },
    };
    if !meta.is_dir() {
        return bad_request_response(
            "invalid_directory",
            format!("path `{}` is not a directory", display_path(&requested)),
        );
    }

    let canonical = match tokio::fs::canonicalize(&requested).await {
        Ok(path) => path,
        Err(error) => {
            return bad_request_response(
                "invalid_directory",
                format!(
                    "failed to resolve directory `{}`: {error}",
                    display_path(&requested)
                ),
            );
        },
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
    while let Ok(Some(entry)) = read_dir.next_entry().await {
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

    let parent_input = resolve_input_path(raw_parent);
    let parent_meta = match tokio::fs::metadata(&parent_input).await {
        Ok(meta) => meta,
        Err(error) => {
            return bad_request_response(
                "invalid_parent_directory",
                format!(
                    "parent directory `{}` cannot be accessed: {error}",
                    display_path(&parent_input)
                ),
            );
        },
    };
    if !parent_meta.is_dir() {
        return bad_request_response(
            "invalid_parent_directory",
            format!(
                "parent path `{}` is not a directory",
                display_path(&parent_input)
            ),
        );
    }

    let canonical_parent = match tokio::fs::canonicalize(&parent_input).await {
        Ok(path) => path,
        Err(error) => {
            return bad_request_response(
                "invalid_parent_directory",
                format!(
                    "failed to resolve parent directory `{}`: {error}",
                    display_path(&parent_input)
                ),
            );
        },
    };

    let target = canonical_parent.join(name);
    if tokio::fs::try_exists(&target).await.unwrap_or(false) {
        return conflict_response(
            "directory_already_exists",
            format!("directory `{name}` already exists"),
        );
    }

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

fn default_browse_dir() -> PathBuf {
    std::env::current_dir()
        .ok()
        .filter(|path| path.is_dir())
        .unwrap_or_else(user_home_dir)
}

fn resolve_input_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return user_home_dir();
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        return user_home_dir().join(rest);
    }
    PathBuf::from(trimmed)
}

fn display_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(unc_rest) = raw.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc_rest}");
    }
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        return stripped.to_owned();
    }
    raw.into_owned()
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
    let mut roots = Vec::new();
    let mut seen = HashSet::new();

    if let Ok(cwd) = std::env::current_dir() {
        push_root_if_dir(&mut roots, &mut seen, "当前目录", &cwd).await;
    }

    let home = user_home_dir();
    push_root_if_dir(&mut roots, &mut seen, "主目录", &home).await;
    push_root_if_dir(&mut roots, &mut seen, "桌面", &home.join("Desktop")).await;
    push_root_if_dir(&mut roots, &mut seen, "文档", &home.join("Documents")).await;

    #[cfg(windows)]
    {
        for letter in 'A'..='Z' {
            let drive = format!("{letter}:\\");
            let label = format!("{letter}:");
            push_root_if_dir(&mut roots, &mut seen, &label, Path::new(&drive)).await;
        }
    }

    #[cfg(not(windows))]
    {
        push_root_if_dir(&mut roots, &mut seen, "/", Path::new("/")).await;
    }

    roots
}

async fn push_root_if_dir(
    roots: &mut Vec<DirectoryRootDto>,
    seen: &mut HashSet<PathBuf>,
    label: &str,
    path: &Path,
) {
    let Ok(meta) = tokio::fs::metadata(path).await else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let canonical = tokio::fs::canonicalize(path)
        .await
        .unwrap_or_else(|_| path.to_path_buf());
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
