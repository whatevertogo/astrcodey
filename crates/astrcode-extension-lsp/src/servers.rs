//! Language server discovery, configuration overrides, and `file://` URI mapping.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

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
        return Ok(ResolvedServer {
            language_id: lang.to_owned(),
            command: spec.command.clone(),
            args: spec.args.clone(),
        });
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
        return Ok(ResolvedServer {
            language_id: lang.clone(),
            command: spec.command.clone(),
            args: spec.args.clone(),
        });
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
        return Ok(ResolvedServer {
            language_id: builtin.language_id.to_owned(),
            command: spec.command.clone(),
            args: spec.args.clone(),
        });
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

/// Checks whether `command` exists on `PATH` (or as a direct executable path).
pub(crate) fn binary_on_path(command: &str) -> bool {
    let candidate = Path::new(command);
    if candidate.components().count() > 1 {
        return candidate.is_file();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        if dir.join(command).is_file() {
            return true;
        }
        #[cfg(windows)]
        {
            for ext in [".exe", ".cmd", ".bat"] {
                if dir.join(format!("{command}{ext}")).is_file() {
                    return true;
                }
            }
        }
    }
    false
}

/// Converts a local absolute path into an RFC 8089 `file://` URI accepted by LSP servers.
pub(crate) fn path_to_file_uri(path: &Path) -> String {
    let raw_str = path.to_string_lossy();
    let raw = if let Some(unc) = raw_str.strip_prefix(r"\\?\UNC\") {
        format!("//{}", unc.replace('\\', "/"))
    } else if let Some(verbatim) = raw_str.strip_prefix(r"\\?\") {
        verbatim.replace('\\', "/")
    } else {
        raw_str.replace('\\', "/")
    };
    let normalized = if raw.starts_with('/') {
        raw
    } else {
        // Windows drive paths like `E:/astrcodey/src/lib.rs` become `/E:/astrcodey/src/lib.rs`.
        format!("/{raw}")
    };
    let mut encoded = String::with_capacity("file://".len() + normalized.len() + 16);
    encoded.push_str("file://");
    for byte in normalized.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => {
                encoded.push(byte as char)
            },
            other => {
                encoded.push_str(&format!("%{other:02X}"));
            },
        }
    }
    encoded
}

/// Converts a `file://` URI back into a workspace-relative display path when inside `workspace_root`.
pub(crate) fn uri_to_display_path(uri: &str, workspace_root: &Path) -> String {
    let Some(stripped) = uri.strip_prefix("file://") else {
        return uri.to_owned();
    };
    let decoded = percent_decode(stripped);
    let path_str =
        if cfg!(windows) && decoded.starts_with('/') && decoded.as_bytes().get(2) == Some(&b':') {
            &decoded[1..]
        } else {
            decoded.as_str()
        };
    let path = PathBuf::from(path_str);
    if let Ok(rel) = path.strip_prefix(workspace_root) {
        return rel.to_string_lossy().replace('\\', "/");
    }
    // Fallback case-insensitive Windows drive prefix strip.
    let ws_norm = workspace_root
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_owned();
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

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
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
        assert!(!uri_to_display_path(&cjk_uri, Path::new("/ab")).is_empty());
    }
}
