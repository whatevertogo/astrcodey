//! Event → DTO 投影。
//!
//! 子模块按职责切分：
//! - `args`: 工具参数 → 折叠摘要文本。
//! - `blocks`: payload/message → ConversationBlockDto。
//! - `live`: 实时与历史重放 event → ConversationDeltaDto。
//! - `snapshot`: session read model → ConversationStateResponseDto 与最新时间线装饰。

use std::collections::BTreeMap;

pub(in crate::http) mod args;
pub(in crate::http) mod blocks;
pub(in crate::http) mod live;
pub(in crate::http) mod snapshot;

const DEFAULT_PROJECTLESS_SESSION_TITLE: &str = "新对话";

fn session_title_from_working_dir(working_dir: &str) -> String {
    std::path::Path::new(working_dir)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(working_dir)
        .to_string()
}

pub(in crate::http) fn fallback_session_title(
    working_dir: &str,
    default_workspace_dir: Option<&str>,
) -> String {
    if default_workspace_dir.is_some_and(|default_dir| {
        crate::http::routes::filesystem::is_same_workspace_dir(working_dir, default_dir)
    }) {
        return DEFAULT_PROJECTLESS_SESSION_TITLE.to_owned();
    }
    session_title_from_working_dir(working_dir)
}

fn metadata_with_duration(
    entries: impl ExactSizeIterator<Item = (String, serde_json::Value)>,
    duration_ms: Option<u64>,
) -> Option<serde_json::Value> {
    if entries.len() == 0 && duration_ms.is_none() {
        return None;
    }
    let mut map =
        serde_json::Map::with_capacity(entries.len() + usize::from(duration_ms.is_some()));
    for (key, value) in entries {
        map.insert(key, value);
    }
    if let Some(duration_ms) = duration_ms {
        map.insert("durationMs".into(), duration_ms.into());
    }
    Some(serde_json::Value::Object(map))
}

pub(in crate::http) fn tool_terminal_metadata(
    metadata: &BTreeMap<String, serde_json::Value>,
    duration_ms: Option<u64>,
) -> Option<serde_json::Value> {
    metadata_with_duration(
        metadata.iter().map(|(k, v)| (k.clone(), v.clone())),
        duration_ms,
    )
}

pub(in crate::http) fn into_tool_terminal_metadata(
    metadata: BTreeMap<String, serde_json::Value>,
    duration_ms: Option<u64>,
) -> Option<serde_json::Value> {
    metadata_with_duration(metadata.into_iter(), duration_ms)
}
