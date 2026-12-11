//! 从工具参数 JSON 与 `ToolPlan` 提取并归一化路径。

use std::path::{Path, PathBuf};

use astrcode_core::{
    hostpaths::{normalize_lexical_path, resolve_path},
    tool::access::ResourceAccess,
};
use globset::GlobSet;

/// 常见工具参数字段名（当工具未在 `ToolPlan` 声明 `ResourceAccess::File` 时的兜底）。
const PATH_KEYS: &[&str] = &[
    "path",
    "file",
    "filePath",
    "target",
    "directory",
    "dir",
    "cwd",
];

/// 合并 `ToolPlan` 声明的 `ResourceAccess::File` 与参数 JSON 中的路径字段，去重返回。
pub(super) fn extract_permission_paths(
    input: &serde_json::Value,
    resource_accesses: &[ResourceAccess],
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for access in resource_accesses {
        if let ResourceAccess::File { path, .. } = access
            && !path.is_empty()
        {
            paths.push(PathBuf::from(path));
        }
    }
    collect_paths(input, &mut paths);
    paths.sort();
    paths.dedup();
    paths
}

fn collect_paths(value: &serde_json::Value, out: &mut Vec<PathBuf>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map {
                if PATH_KEYS.contains(&key.as_str()) {
                    push_path_value(val, out);
                } else if key == "paths" || key == "files" {
                    if let serde_json::Value::Array(items) = val {
                        for item in items {
                            push_path_value(item, out);
                        }
                    }
                } else {
                    collect_paths(val, out);
                }
            }
        },
        serde_json::Value::Array(items) => {
            for item in items {
                collect_paths(item, out);
            }
        },
        _ => {},
    }
}

fn push_path_value(value: &serde_json::Value, out: &mut Vec<PathBuf>) {
    if let Some(text) = value.as_str()
        && !text.is_empty()
    {
        out.push(PathBuf::from(text));
    }
}

/// 将路径做词法归一化并尽量转为相对 `working_dir` 的 `/` 分隔字符串，供 glob 与规则键使用。
pub(super) fn path_for_matching(path: &Path, working_dir: &Path) -> String {
    let normalized_resolved = normalize_lexical_path(&resolve_path(working_dir, path));
    relative_match_key(&normalized_resolved, working_dir)
}

fn relative_match_key(normalized_resolved: &Path, working_dir: &Path) -> String {
    let normalized_root = normalize_lexical_path(working_dir);
    let matched = normalized_resolved
        .strip_prefix(&normalized_root)
        .unwrap_or(normalized_resolved);
    let rendered = matched.to_string_lossy().replace('\\', "/");
    rendered.trim_start_matches("./").to_string()
}

/// 路径命中 glob：同时检查归一化后的相对路径与完整路径。
pub(super) fn path_matches_glob(path: &Path, working_dir: &Path, globset: &GlobSet) -> bool {
    let normalized_resolved = normalize_lexical_path(&resolve_path(working_dir, path));
    let rel = relative_match_key(&normalized_resolved, working_dir);
    if globset.is_match(&rel) {
        return true;
    }
    let full = normalized_resolved.to_string_lossy().replace('\\', "/");
    globset.is_match(&full)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use astrcode_core::tool::access::ResourceAccess;

    use super::{extract_permission_paths, path_for_matching};

    #[test]
    fn extracts_plan_and_argument_paths_and_normalizes_for_matching() {
        let paths = extract_permission_paths(
            &serde_json::json!({"path": "src/main.rs", "cwd": "secrets"}),
            &[ResourceAccess::write_file(".env")],
        );
        assert_eq!(
            paths,
            vec![
                PathBuf::from(".env"),
                PathBuf::from("secrets"),
                PathBuf::from("src/main.rs"),
            ]
        );
        assert_eq!(
            path_for_matching(Path::new("./src/../.env"), Path::new("/project")),
            ".env"
        );
        assert_eq!(
            path_for_matching(Path::new("/project/sub/./.env"), Path::new("/project")),
            "sub/.env"
        );
    }
}
