//! Language server discovery, configuration overrides, and `file://` URI mapping.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use url::Url;

/// Configuration for one language server executable.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ServerSpec {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// File extensions (lowercase, without leading dot) handled by this server.
    #[serde(default)]
    pub extensions: Vec<String>,
}

/// Resolved server launch descriptor for a given file/language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedServer {
    pub language_id: String,
    pub command: String,
    pub args: Vec<String>,
}

impl ResolvedServer {
    fn from_spec(language_id: impl Into<String>, spec: &ServerSpec) -> Self {
        Self {
            language_id: language_id.into(),
            command: spec.command.clone(),
            args: spec.args.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BuiltinServer {
    language_id: &'static str,
    extensions: &'static [&'static str],
    candidates: &'static [(&'static str, &'static [&'static str])],
}

const BUILTIN_SERVERS: &[BuiltinServer] = &[
    BuiltinServer {
        language_id: "rust",
        extensions: &["rs"],
        candidates: &[("rust-analyzer", &[])],
    },
    BuiltinServer {
        language_id: "typescript",
        extensions: &["ts", "tsx", "mts", "cts"],
        candidates: &[("typescript-language-server", &["--stdio"])],
    },
    BuiltinServer {
        language_id: "javascript",
        extensions: &["js", "jsx", "mjs", "cjs"],
        candidates: &[("typescript-language-server", &["--stdio"])],
    },
    BuiltinServer {
        language_id: "python",
        extensions: &["py", "pyi"],
        candidates: &[
            ("pyright-langserver", &["--stdio"]),
            ("basedpyright-langserver", &["--stdio"]),
            ("pylsp", &[]),
        ],
    },
    BuiltinServer {
        language_id: "go",
        extensions: &["go"],
        candidates: &[("gopls", &[])],
    },
    BuiltinServer {
        language_id: "cpp",
        extensions: &["c", "h", "cc", "cpp", "cxx", "hpp", "hh"],
        candidates: &[("clangd", &[])],
    },
];

/// Resolves the language ID and installed server binary for `path` (or explicit `language_id`).
pub(crate) fn resolve_server(
    path: Option<&Path>,
    explicit_language: Option<&str>,
    overrides: &BTreeMap<String, ServerSpec>,
) -> Result<ResolvedServer, String> {
    let ext = path
        .and_then(Path::extension)
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());

    // 1. User-configured overrides take precedence (by explicit language or matching extension).
    if let Some(lang) = explicit_language.map(str::trim).filter(|s| !s.is_empty())
        && let Some(spec) = overrides.get(lang)
    {
        return Ok(ResolvedServer::from_spec(lang, spec));
    }
    if let Some(ext_str) = ext.as_deref()
        && let Some((lang, spec)) = overrides.iter().find(|(_, spec)| {
            spec.extensions.iter().any(|candidate| {
                candidate
                    .trim_start_matches('.')
                    .eq_ignore_ascii_case(ext_str)
            })
        })
    {
        return Ok(ResolvedServer::from_spec(lang.clone(), spec));
    }

    // 2. Match built-in server definitions.
    let builtin = if let Some(lang) = explicit_language.map(str::trim).filter(|s| !s.is_empty()) {
        BUILTIN_SERVERS
            .iter()
            .find(|entry| entry.language_id.eq_ignore_ascii_case(lang))
    } else if let Some(ext_str) = ext.as_deref() {
        BUILTIN_SERVERS
            .iter()
            .find(|entry| entry.extensions.contains(&ext_str))
    } else {
        None
    };

    let Some(builtin) = builtin else {
        let target = explicit_language
            .or(ext.as_deref())
            .unwrap_or("unknown file type");
        return Err(format!(
            "no LSP server configured for `{target}`. Configure one under \
             `extensions.astrcode-lsp.servers` or fall back to `grep`/`read`."
        ));
    };

    if let Some(spec) = overrides.get(builtin.language_id) {
        return Ok(ResolvedServer::from_spec(builtin.language_id, spec));
    }

    for (command, args) in builtin.candidates {
        if binary_on_path(command) {
            return Ok(ResolvedServer {
                language_id: builtin.language_id.to_owned(),
                command: (*command).to_owned(),
                args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            });
        }
    }

    let expected: Vec<&str> = builtin.candidates.iter().map(|(cmd, _)| *cmd).collect();
    Err(format!(
        "language server for `{}` is not installed on PATH (tried: {}). Install one or fall back \
         to `grep`/`read`.",
        builtin.language_id,
        expected.join(", ")
    ))
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

#[cfg(windows)]
fn windows_pathext_candidates() -> Vec<String> {
    let raw = std::env::var("PATHEXT")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_owned());
    raw.split(';')
        .map(str::trim)
        .filter(|ext| !ext.is_empty())
        .map(|ext| {
            if ext.starts_with('.') {
                ext.to_owned()
            } else {
                format!(".{ext}")
            }
        })
        .collect()
}

/// Checks whether `command` exists on `PATH` (or as a direct executable path).
pub(crate) fn binary_on_path(command: &str) -> bool {
    let candidate = Path::new(command);
    #[cfg(windows)]
    let pathext = candidate
        .extension()
        .is_none()
        .then(windows_pathext_candidates);

    if candidate.components().count() > 1 {
        if is_executable_file(candidate) {
            return true;
        }
        #[cfg(windows)]
        if let Some(exts) = pathext.as_deref() {
            return exts
                .iter()
                .any(|ext| is_executable_file(Path::new(&format!("{command}{ext}"))));
        }
        return false;
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        if is_executable_file(&dir.join(command)) {
            return true;
        }
        #[cfg(windows)]
        if let Some(exts) = pathext.as_deref() {
            for ext in exts {
                if is_executable_file(&dir.join(format!("{command}{ext}"))) {
                    return true;
                }
            }
        }
    }
    false
}

/// Converts a local absolute path into an RFC 8089 `file://` URI accepted by LSP servers.
pub(crate) fn path_to_file_uri(path: &Path) -> String {
    if let Ok(url) = Url::from_file_path(path) {
        return url.into();
    }
    // Cross-platform fallback when formatting non-native absolute paths (e.g. POSIX paths on
    // Windows or Windows verbatim paths on Unix) while still using `url::Url` for RFC encoding.
    let raw_str = path.to_string_lossy();
    let raw = if let Some(unc) = raw_str.strip_prefix(r"\\?\UNC\") {
        format!("//{}", unc.replace('\\', "/"))
    } else if let Some(verbatim) = raw_str.strip_prefix(r"\\?\") {
        verbatim.replace('\\', "/")
    } else {
        raw_str.replace('\\', "/")
    };
    if let Ok(mut url) = Url::parse("file:///") {
        if let Some(unc_rest) = raw.strip_prefix("//") {
            if let Some((host, rest)) = unc_rest.split_once('/') {
                let _ = url.set_host(Some(host));
                url.set_path(&format!("/{rest}"));
            } else {
                let _ = url.set_host(Some(unc_rest));
                url.set_path("/");
            }
        } else {
            let normalized = if raw.starts_with('/') {
                raw
            } else {
                format!("/{raw}")
            };
            url.set_path(&normalized);
        }
        return url.into();
    }
    format!("file://{raw}")
}

/// Converts a `file://` URI back into a workspace-relative display path when inside `workspace_root`.
pub(crate) fn uri_to_display_path(uri: &str, workspace_root: &Path) -> String {
    let Ok(parsed) = Url::parse(uri) else {
        return uri.to_owned();
    };
    if parsed.scheme() != "file" {
        return uri.to_owned();
    }
    let path = match parsed.to_file_path() {
        Ok(path) => path,
        Err(()) => {
            // Cross-platform fallback (e.g. POSIX `file:///tmp/...` decoded on Windows):
            // delegate percent-decoding to `url::Url::to_file_path` via a synthetic drive prefix.
            let decoded = decode_non_native_file_url(&parsed);
            PathBuf::from(decoded)
        },
    };
    if let Ok(rel) = path.strip_prefix(workspace_root) {
        return rel.to_string_lossy().replace('\\', "/");
    }
    // Fallback case-insensitive Windows drive prefix strip.
    let ws_norm = workspace_root
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_owned();
    let path_str = path.to_string_lossy();
    let path_norm = path_str.replace('\\', "/");
    if !ws_norm.is_empty()
        && path_norm.len() > ws_norm.len()
        && path_norm.is_char_boundary(ws_norm.len())
        && path_norm[..ws_norm.len()].eq_ignore_ascii_case(&ws_norm)
        && path_norm.as_bytes().get(ws_norm.len()) == Some(&b'/')
    {
        return path_norm[ws_norm.len() + 1..].to_owned();
    }
    path_norm
}

fn decode_non_native_file_url(parsed: &Url) -> String {
    let synthetic = format!("file:///A:{}", parsed.path());
    if let Ok(url) = Url::parse(&synthetic)
        && let Ok(path) = url.to_file_path()
    {
        let text = path.to_string_lossy();
        let stripped = text
            .strip_prefix("A:")
            .or_else(|| text.strip_prefix("a:"))
            .unwrap_or(&text);
        return stripped.replace('\\', "/");
    }
    parsed.path().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_file_uris_and_resolves_custom_overrides() {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "zig".into(),
            ServerSpec {
                command: "zls".into(),
                args: vec![],
                extensions: vec!["zig".into()],
            },
        );
        let resolved = resolve_server(Some(Path::new("src/main.zig")), None, &overrides)
            .expect("custom zig server");
        assert_eq!(resolved.language_id, "zig");
        assert_eq!(resolved.command, "zls");

        let posix_uri = path_to_file_uri(Path::new("/tmp/my repo/lib.rs"));
        assert_eq!(posix_uri, "file:///tmp/my%20repo/lib.rs");
        assert_eq!(
            uri_to_display_path(&posix_uri, Path::new("/tmp/my repo")),
            "lib.rs"
        );

        let verbatim_uri = path_to_file_uri(Path::new(r"\\?\C:\repo\src\lib.rs"));
        assert_eq!(verbatim_uri, "file:///C:/repo/src/lib.rs");

        // Multi-byte UTF-8 paths must never panic when ws_norm.len() lands mid-character.
        let cjk_uri = path_to_file_uri(Path::new("/中文目录/文件.rs"));
        assert_eq!(
            uri_to_display_path(&cjk_uri, Path::new("/中文目录")),
            "文件.rs"
        );
        assert!(!uri_to_display_path(&cjk_uri, Path::new("/ab")).is_empty());

        // Special characters like `+` and `#` round-trip accurately via `url::Url`.
        let special_uri = path_to_file_uri(Path::new("/tmp/c++ dir/a#1.rs"));
        assert_eq!(special_uri, "file:///tmp/c++%20dir/a%231.rs");
        assert_eq!(
            uri_to_display_path(&special_uri, Path::new("/tmp/c++ dir")),
            "a#1.rs"
        );
    }
}
