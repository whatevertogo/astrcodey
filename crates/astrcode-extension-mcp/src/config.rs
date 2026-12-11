use std::{
    collections::BTreeMap,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
};

use astrcode_extension_sdk::hostpaths;
use serde::Deserialize;

/// 全局 MCP 配置文件：`~/.astrcode/mcp.json`。
fn global_config_path() -> PathBuf {
    hostpaths::astrcode_dir().join("mcp.json")
}

/// 项目级 MCP 配置文件：`<workspace>/.astrcode/mcp.json`。
fn project_config_path(workspace: &str) -> PathBuf {
    PathBuf::from(workspace).join(".astrcode").join("mcp.json")
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum McpServerTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<PathBuf>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpConfig {
    pub(crate) servers: Vec<McpServerConfig>,
    pub(crate) diagnostics: Vec<String>,
    pub(crate) fingerprint: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct McpServerConfig {
    pub(crate) name: String,
    pub(crate) transport: McpServerTransport,
}

#[derive(Debug, Deserialize)]
struct RawMcpConfig {
    #[serde(default, rename = "mcpServers")]
    mcp_servers: BTreeMap<String, RawMcpServerConfig>,
}

#[derive(Debug, Deserialize)]
struct RawMcpServerConfig {
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    r#type: Option<String>,
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

pub(crate) async fn load_config_async(working_dir: &str) -> McpConfig {
    let working_dir = working_dir.to_owned();
    tokio::task::spawn_blocking(move || load_config(&working_dir))
        .await
        .unwrap_or_else(|error| McpConfig {
            servers: Vec::new(),
            diagnostics: vec![format!("load MCP config task failed: {error}")],
            fingerprint: 0,
        })
}

pub(crate) async fn load_global_only_async() -> McpConfig {
    tokio::task::spawn_blocking(load_global_only)
        .await
        .unwrap_or_else(|error| McpConfig {
            servers: Vec::new(),
            diagnostics: vec![format!("load global MCP config task failed: {error}")],
            fingerprint: 0,
        })
}

pub(crate) fn load_config(working_dir: &str) -> McpConfig {
    let project_path = project_config_path(working_dir);
    load_config_from_paths(
        &global_config_path(),
        Some(&project_path),
        working_dir,
        project_mcp_enabled(),
    )
}

/// Load only the global MCP config (no project config).
pub(crate) fn load_global_only() -> McpConfig {
    load_config_from_paths(&global_config_path(), None, "", false)
}

fn project_mcp_enabled() -> bool {
    std::env::var("ASTRCODE_ENABLE_PROJECT_MCP")
        .map(|value| value == "1")
        .unwrap_or(false)
}

fn load_config_from_paths(
    global_path: &Path,
    project_path: Option<&Path>,
    working_dir: &str,
    project_enabled: bool,
) -> McpConfig {
    let mut merged = BTreeMap::new();
    let mut diagnostics = Vec::new();

    load_one_config(
        global_path,
        ConfigScope::Global,
        working_dir,
        &mut merged,
        &mut diagnostics,
    );

    if let Some(project_path) = project_path
        && project_path.exists()
    {
        if project_enabled {
            load_one_config(
                project_path,
                ConfigScope::Project,
                working_dir,
                &mut merged,
                &mut diagnostics,
            );
        } else {
            diagnostics.push(format!(
                "project MCP config {} ignored; set ASTRCODE_ENABLE_PROJECT_MCP=1 to enable",
                project_path.display()
            ));
        }
    }

    let servers = merged.into_values().collect::<Vec<_>>();
    let fingerprint = config_fingerprint(&servers, &diagnostics);
    McpConfig {
        servers,
        diagnostics,
        fingerprint,
    }
}

fn config_fingerprint(servers: &[McpServerConfig], diagnostics: &[String]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    servers.hash(&mut hasher);
    diagnostics.hash(&mut hasher);
    hasher.finish()
}

#[derive(Debug, Clone, Copy)]
enum ConfigScope {
    Global,
    Project,
}

fn load_one_config(
    path: &Path,
    scope: ConfigScope,
    working_dir: &str,
    merged: &mut BTreeMap<String, McpServerConfig>,
    diagnostics: &mut Vec<String>,
) {
    if !path.exists() {
        return;
    }

    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            diagnostics.push(format!("read MCP config {}: {error}", path.display()));
            return;
        },
    };
    let raw = match serde_json::from_slice::<RawMcpConfig>(&bytes) {
        Ok(raw) => raw,
        Err(error) => {
            diagnostics.push(format!("parse MCP config {}: {error}", path.display()));
            return;
        },
    };

    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    for (name, server) in raw.mcp_servers {
        let Some(config) = validate_server(name, server, base_dir, scope, working_dir, diagnostics)
        else {
            continue;
        };
        merged.insert(config.name.clone(), config);
    }
}

fn validate_server(
    name: String,
    raw: RawMcpServerConfig,
    base_dir: &Path,
    scope: ConfigScope,
    working_dir: &str,
    diagnostics: &mut Vec<String>,
) -> Option<McpServerConfig> {
    if name.trim().is_empty() {
        diagnostics.push("skip MCP server with empty name".into());
        return None;
    }

    match raw.r#type.as_deref() {
        None | Some("stdio") => {
            let command = match raw.command.filter(|cmd| !cmd.trim().is_empty()) {
                Some(cmd) => cmd,
                None => {
                    diagnostics.push(format!(
                        "skip MCP server {name}: command is required for stdio transport"
                    ));
                    return None;
                },
            };
            let Ok(cwd) = resolve_cwd(raw.cwd, &name, base_dir, scope, working_dir, diagnostics)
            else {
                return None;
            };
            Some(McpServerConfig {
                name,
                transport: McpServerTransport::Stdio {
                    command,
                    args: raw.args,
                    env: raw.env,
                    cwd,
                },
            })
        },
        Some("http") => {
            let url = match raw.url.filter(|u| !u.trim().is_empty()) {
                Some(url) => url,
                None => {
                    diagnostics.push(format!(
                        "skip MCP server {name}: url is required for http transport"
                    ));
                    return None;
                },
            };
            match url::Url::parse(&url) {
                Ok(parsed)
                    if matches!(parsed.scheme(), "http" | "https")
                        && parsed.host_str().is_some() => {},
                Ok(_) => {
                    diagnostics.push(format!(
                        "skip MCP server {name}: http transport url must use http or https with a \
                         host"
                    ));
                    return None;
                },
                Err(error) => {
                    diagnostics.push(format!(
                        "skip MCP server {name}: invalid url '{url}': {error}"
                    ));
                    return None;
                },
            }
            Some(McpServerConfig {
                name,
                transport: McpServerTransport::Http {
                    url,
                    headers: raw.headers,
                },
            })
        },
        Some(other) => {
            diagnostics.push(format!(
                "skip MCP server {name}: unknown type '{other}', expected 'stdio' or 'http'"
            ));
            None
        },
    }
}

fn resolve_cwd(
    raw_cwd: Option<String>,
    name: &str,
    base_dir: &Path,
    scope: ConfigScope,
    working_dir: &str,
    diagnostics: &mut Vec<String>,
) -> Result<Option<PathBuf>, ()> {
    match raw_cwd {
        Some(cwd) if cwd.trim().is_empty() => Ok(None),
        Some(cwd) => {
            let resolved = hostpaths::resolve_path(base_dir, Path::new(&cwd));
            if matches!(scope, ConfigScope::Project)
                && !hostpaths::is_path_within(&resolved, Path::new(working_dir))
            {
                diagnostics.push(format!(
                    "skip MCP server {name}: cwd {} is outside workspace {}",
                    resolved.display(),
                    working_dir
                ));
                return Err(());
            }
            Ok(Some(resolved))
        },
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn missing_config_returns_empty_servers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let project = root.join("project.json");
        let config = load_config_from_paths(
            &root.join("global.json"),
            Some(&project),
            &root.to_string_lossy(),
            false,
        );

        assert!(config.servers.is_empty());
        assert!(config.diagnostics.is_empty());
    }

    #[test]
    fn project_overrides_global_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let global = root.join("global.json");
        let project = root.join("project.json");
        fs::write(
            &global,
            r#"{"mcpServers":{"same":{"command":"global","args":["a"]}}}"#,
        )
        .unwrap();
        fs::write(
            &project,
            r#"{"mcpServers":{"same":{"command":"project","args":["b"]}}}"#,
        )
        .unwrap();

        let config = load_config_from_paths(&global, Some(&project), &root.to_string_lossy(), true);

        assert_eq!(config.servers.len(), 1);
        match &config.servers[0].transport {
            McpServerTransport::Stdio { command, args, .. } => {
                assert_eq!(command, "project");
                assert_eq!(args, &vec!["b".to_string()]);
            },
            other => panic!("expected stdio transport, got {other:?}"),
        }
    }

    #[test]
    fn fingerprint_changes_when_config_content_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let global = root.join("global.json");
        let project = root.join("project.json");
        fs::write(
            &global,
            r#"{"mcpServers":{"same":{"command":"first","args":["a"]}}}"#,
        )
        .unwrap();
        let first = load_config_from_paths(&global, Some(&project), &root.to_string_lossy(), false);

        fs::write(
            &global,
            r#"{"mcpServers":{"same":{"command":"second","args":["b"]}}}"#,
        )
        .unwrap();
        let second =
            load_config_from_paths(&global, Some(&project), &root.to_string_lossy(), false);

        assert_ne!(first.fingerprint, second.fingerprint);
    }

    #[test]
    fn project_config_is_gated() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let project = root.join("project.json");
        fs::write(
            &project,
            r#"{"mcpServers":{"project":{"command":"project"}}}"#,
        )
        .unwrap();

        let config = load_config_from_paths(
            &root.join("global.json"),
            Some(&project),
            &root.to_string_lossy(),
            false,
        );

        assert!(config.servers.is_empty());
        assert!(config.diagnostics[0].contains("ignored"));
    }

    #[test]
    fn malformed_config_is_diagnostic_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let global = root.join("global.json");
        fs::write(&global, "{not-json").unwrap();

        let project = root.join("project.json");
        let config =
            load_config_from_paths(&global, Some(&project), &root.to_string_lossy(), false);

        assert!(config.servers.is_empty());
        assert!(config.diagnostics[0].contains("parse MCP config"));
    }

    #[test]
    fn invalid_servers_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let global = root.join("global.json");
        fs::write(
            &global,
            r#"{"mcpServers":{"empty":{"command":""},"ok":{"command":"node"}}}"#,
        )
        .unwrap();

        let project = root.join("project.json");
        let config =
            load_config_from_paths(&global, Some(&project), &root.to_string_lossy(), false);

        assert_eq!(config.servers.len(), 1);
        assert_eq!(config.servers[0].name, "ok");
        assert!(config.diagnostics[0].contains("command is required"));
    }

    // ── HTTP transport tests ───────────────────────────────────────────

    #[test]
    fn parses_http_server_config() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let global = root.join("global.json");
        fs::write(
            &global,
            r#"{"mcpServers":{"web":{"type":"http","url":"https://example.com/mcp","headers":{"Authorization":"Bearer xyz"}}}}"#,
        )
        .unwrap();

        let project = root.join("project.json");
        let config =
            load_config_from_paths(&global, Some(&project), &root.to_string_lossy(), false);

        assert_eq!(config.servers.len(), 1);
        assert_eq!(config.servers[0].name, "web");
        match &config.servers[0].transport {
            McpServerTransport::Http { url, headers } => {
                assert_eq!(url, "https://example.com/mcp");
                assert_eq!(
                    headers.get("Authorization"),
                    Some(&"Bearer xyz".to_string())
                );
            },
            other => panic!("expected http transport, got {other:?}"),
        }
    }

    #[test]
    fn project_server_with_out_of_workspace_cwd_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let project = workspace.join("project.json");
        fs::write(
            &project,
            r#"{"mcpServers":{"escape":{"command":"node","cwd":"../outside"},"safe":{"command":"node","cwd":"."}}}"#,
        )
        .unwrap();

        let config = load_config_from_paths(
            &dir.path().join("global.json"),
            Some(&project),
            &workspace.to_string_lossy(),
            true,
        );

        assert_eq!(config.servers.len(), 1);
        assert_eq!(config.servers[0].name, "safe");
        assert!(
            config
                .diagnostics
                .iter()
                .any(|d| d.contains("skip MCP server escape") && d.contains("outside workspace"))
        );
    }

    #[test]
    fn http_server_without_url_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let global = root.join("global.json");
        fs::write(&global, r#"{"mcpServers":{"bad":{"type":"http"}}}"#).unwrap();

        let project = root.join("project.json");
        let config =
            load_config_from_paths(&global, Some(&project), &root.to_string_lossy(), false);

        assert!(config.servers.is_empty());
        assert!(config.diagnostics[0].contains("url is required"));
    }

    #[test]
    fn http_server_with_unknown_type_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let global = root.join("global.json");
        fs::write(
            &global,
            r#"{"mcpServers":{"bad":{"type":"grpc","url":"http://x"}}}"#,
        )
        .unwrap();

        let project = root.join("project.json");
        let config =
            load_config_from_paths(&global, Some(&project), &root.to_string_lossy(), false);

        assert!(config.servers.is_empty());
        assert!(config.diagnostics[0].contains("unknown type"));
    }

    #[test]
    fn mixed_stdio_and_http_servers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let global = root.join("global.json");
        fs::write(
            &global,
            r#"{"mcpServers":{"local":{"command":"node"},"remote":{"type":"http","url":"https://example.com/mcp"}}}"#,
        )
        .unwrap();

        let project = root.join("project.json");
        let config =
            load_config_from_paths(&global, Some(&project), &root.to_string_lossy(), false);

        assert_eq!(config.servers.len(), 2);
        let local = config.servers.iter().find(|s| s.name == "local").unwrap();
        match &local.transport {
            McpServerTransport::Stdio { command, .. } => assert_eq!(command, "node"),
            other => panic!("expected stdio transport, got {other:?}"),
        }
        let remote = config.servers.iter().find(|s| s.name == "remote").unwrap();
        match &remote.transport {
            McpServerTransport::Http { url, .. } => assert_eq!(url, "https://example.com/mcp"),
            other => panic!("expected http transport, got {other:?}"),
        }
    }
}
