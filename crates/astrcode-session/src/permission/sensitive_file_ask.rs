use std::collections::BTreeSet;

use astrcode_core::hostpaths::{
    has_sensitive_path_component, pattern_explicitly_targets_sensitive_path,
};
use globset::GlobBuilder;

use super::{
    PermissionContext, PermissionPolicy, PermissionRequirement, PolicyDecision,
    paths::path_for_matching,
};

/// 代表性敏感路径探针，与 `astrcode_core::hostpaths::SENSITIVE_PATH_ENTRIES` 保持同步，
/// 用于识别通过通配符混淆（如 `**/.npmr?`、`**/.en?`、`**/.*`）仅瞄准敏感文件的搜索模式，
/// 同时避免把 `**/*.rs`、`*.ts`、`**/*` 等常规搜索误判为敏感。
const SENSITIVE_PROBE_PATHS: &[&str] = &[
    ".env",
    ".env.local",
    "sub/.env",
    "sub/.env.production",
    ".git",
    ".git/config",
    "sub/.git",
    "sub/.git/HEAD",
    ".ssh",
    ".ssh/id_rsa",
    "sub/.ssh",
    "sub/.ssh/id_ed25519",
    ".aws",
    ".aws/credentials",
    "sub/.aws/credentials",
    ".azure",
    ".azure/config",
    "sub/.azure/config",
    ".gcloud",
    ".gcloud/credentials.json",
    "sub/.gcloud/credentials.json",
    ".kube",
    ".kube/config",
    "sub/.kube",
    "sub/.kube/config",
    ".gitconfig",
    "sub/.gitconfig",
    ".npmrc",
    "sub/.npmrc",
    ".pypirc",
    "sub/.pypirc",
    ".netrc",
    "sub/.netrc",
    "credentials.json",
    "sub/credentials.yaml",
    "secret.yaml",
    "sub/secret_token.txt",
    "cert.pem",
    "sub/cert.pem",
    "server.key",
    "sub/server.key",
    "id_rsa",
    "sub/id_rsa",
    "id_ed25519",
    "sub/id_ed25519",
];

const BENIGN_PROBE_PATHS: &[&str] = &["src/lib.rs", "README.md", "package.json", "sub/main.txt"];

const MAX_BRACE_EXPANSIONS: usize = 64;

pub(super) struct SensitiveFileAskPolicy;

impl PermissionPolicy for SensitiveFileAskPolicy {
    fn evaluate(&self, ctx: &PermissionContext<'_>) -> PolicyDecision {
        let mut requirements = Vec::new();
        let mut seen_keys = BTreeSet::new();

        for path in ctx.paths() {
            let rel = path_for_matching(path, ctx.working_dir);
            if has_sensitive_path_component(path)
                || has_sensitive_path_component(std::path::Path::new(&rel))
            {
                let key = format!("sensitive:{}", rel.to_ascii_lowercase());
                if seen_keys.insert(key.clone()) {
                    requirements.push(PermissionRequirement {
                        prompt: format!("Access sensitive path `{}`?", path.display()),
                        rule_key: Some(key),
                    });
                }
            }
        }

        if let Some(pattern) = sensitive_search_pattern(ctx) {
            let key = format!("sensitive:{}", pattern.to_ascii_lowercase());
            if seen_keys.insert(key.clone()) {
                requirements.push(PermissionRequirement {
                    prompt: format!("Search sensitive path pattern `{pattern}`?"),
                    rule_key: Some(key),
                });
            }
        }

        if requirements.is_empty() {
            PolicyDecision::Pass
        } else {
            PolicyDecision::Ask(requirements)
        }
    }
}

pub(super) fn glob_pattern_targets_sensitive(pattern: &str) -> bool {
    if pattern_explicitly_targets_sensitive_path(pattern) {
        return true;
    }
    if !pattern.contains('{') && !pattern.contains('}') {
        return single_glob_targets_sensitive(pattern);
    }
    // 展开 `{a,b}` 花括号交替，逐分支检查；任一分支瞄准敏感文件或花括号非法/超限均 fail-closed，
    // 防止 `{**/.en?,README.md}` 用良性探针掩护敏感模式。
    let Some(branches) = expand_glob_braces(pattern, MAX_BRACE_EXPANSIONS) else {
        return true;
    };
    branches
        .iter()
        .any(|branch| single_glob_targets_sensitive(branch))
}

fn single_glob_targets_sensitive(pattern: &str) -> bool {
    if pattern_explicitly_targets_sensitive_path(pattern) {
        return true;
    }
    let Ok(glob) = GlobBuilder::new(pattern).case_insensitive(true).build() else {
        // 非法 glob 保守 fail-closed。
        return true;
    };
    let matcher = glob.compile_matcher();
    let hits_sensitive = SENSITIVE_PROBE_PATHS
        .iter()
        .any(|probe| matcher.is_match(probe));
    if !hits_sensitive {
        return false;
    }
    // 像 `**/*` 或 `*` 这类宽泛代码搜索会命中常规源码文件，且 workspace host router
    // 在未显式点名敏感路径时会自动跳过敏感目录，不应每次触发审批弹窗。
    !BENIGN_PROBE_PATHS
        .iter()
        .any(|probe| matcher.is_match(probe))
}

enum BraceSplit<'a> {
    None,
    Invalid,
    Group {
        prefix: &'a str,
        alternatives: Vec<&'a str>,
        suffix: &'a str,
    },
}

fn expand_glob_braces(pattern: &str, max_branches: usize) -> Option<Vec<String>> {
    let mut pending = vec![pattern.to_string()];
    let mut expanded = Vec::new();

    while let Some(current) = pending.pop() {
        let next_branches = match split_first_brace_group(&current) {
            BraceSplit::None => None,
            BraceSplit::Invalid => return None,
            BraceSplit::Group {
                prefix,
                alternatives,
                suffix,
            } => {
                if expanded.len() + pending.len() + alternatives.len() > max_branches {
                    return None;
                }
                Some(
                    alternatives
                        .into_iter()
                        .map(|alt| {
                            let mut branch =
                                String::with_capacity(prefix.len() + alt.len() + suffix.len());
                            branch.push_str(prefix);
                            branch.push_str(alt);
                            branch.push_str(suffix);
                            branch
                        })
                        .collect::<Vec<_>>(),
                )
            },
        };
        match next_branches {
            Some(branches) => pending.extend(branches),
            None => expanded.push(current),
        }
    }

    Some(expanded)
}

fn split_first_brace_group(pattern: &str) -> BraceSplit<'_> {
    let mut escaped = false;
    let mut in_char_class = false;
    let mut open_idx = None;
    let mut depth = 0usize;
    let mut item_start = 0usize;
    let mut alternatives = Vec::new();

    for (idx, ch) in pattern.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if in_char_class {
            if ch == ']' {
                in_char_class = false;
            }
            continue;
        }
        if ch == '[' {
            in_char_class = true;
            continue;
        }

        match ch {
            '{' => {
                if depth == 0 {
                    open_idx = Some(idx);
                    item_start = idx + ch.len_utf8();
                }
                depth += 1;
            },
            ',' if depth == 1 => {
                alternatives.push(&pattern[item_start..idx]);
                item_start = idx + ch.len_utf8();
            },
            '}' => {
                if depth == 0 {
                    return BraceSplit::Invalid;
                }
                depth -= 1;
                if depth == 0 {
                    let Some(open) = open_idx else {
                        return BraceSplit::Invalid;
                    };
                    alternatives.push(&pattern[item_start..idx]);
                    return BraceSplit::Group {
                        prefix: &pattern[..open],
                        alternatives,
                        suffix: &pattern[idx + ch.len_utf8()..],
                    };
                }
            },
            _ => {},
        }
    }

    if depth != 0 {
        BraceSplit::Invalid
    } else {
        BraceSplit::None
    }
}

fn sensitive_search_pattern<'a>(ctx: &'a PermissionContext<'_>) -> Option<&'a str> {
    let field = match ctx.tool_name {
        "grep" => "glob",
        "glob" => "pattern",
        _ => return None,
    };
    let pattern = ctx.tool_input.get(field)?.as_str()?.trim();
    (!pattern.is_empty() && glob_pattern_targets_sensitive(pattern)).then_some(pattern)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use astrcode_core::{permission::ApprovalMode, tool::access::ResourceAccess};

    use super::*;

    #[test]
    fn normalized_case_insensitive_and_plan_sensitive_paths_trigger_ask() {
        for path in [
            ".env",
            "./.env",
            "sub/.env",
            "src/../.env",
            ".ENV",
            ".git/HEAD",
            "sub/.GIT/config",
            ".aws/credentials",
            "sub/.azure/config",
            ".gcloud/application_default_credentials.json",
            ".gitconfig",
            "sub/.npmrc",
            "keys/server.KEY",
        ] {
            let input = serde_json::json!({"path": path});
            let ctx = PermissionContext::new(
                "read",
                &input,
                Path::new("/project"),
                &[],
                ApprovalMode::Manual,
                None,
            );
            assert!(
                matches!(
                    SensitiveFileAskPolicy.evaluate(&ctx),
                    PolicyDecision::Ask(_)
                ),
                "path {path} should trigger ask"
            );
        }

        // `patch` only declares target paths via ToolPlan (`ResourceAccess::File`).
        let patch_input = serde_json::json!({"patch": "--- a/.env\n+++ b/.env"});
        let resources = [ResourceAccess::write_file(".env")];
        let patch_ctx = PermissionContext::new(
            "patch",
            &patch_input,
            Path::new("/project"),
            &resources,
            ApprovalMode::Manual,
            None,
        );
        assert!(matches!(
            SensitiveFileAskPolicy.evaluate(&patch_ctx),
            PolicyDecision::Ask(_)
        ));
    }

    #[test]
    fn git_dotfile_siblings_are_not_false_positives() {
        for path in [
            ".gitignore",
            ".gitattributes",
            ".gitmodules",
            ".github/workflows/ci.yml",
            "src/lib.rs",
        ] {
            let input = serde_json::json!({"path": path});
            let ctx = PermissionContext::new(
                "read",
                &input,
                Path::new("/project"),
                &[],
                ApprovalMode::Manual,
                None,
            );
            assert_eq!(
                SensitiveFileAskPolicy.evaluate(&ctx),
                PolicyDecision::Pass,
                "path {path} should not trigger sensitive ask"
            );
        }
    }

    #[test]
    fn multi_path_call_emits_distinct_requirement_per_sensitive_path() {
        let input = serde_json::json!({"paths": [".env", ".ssh/id_rsa"]});
        let ctx = PermissionContext::new(
            "read",
            &input,
            Path::new("/project"),
            &[],
            ApprovalMode::Manual,
            None,
        );
        let PolicyDecision::Ask(reqs) = SensitiveFileAskPolicy.evaluate(&ctx) else {
            panic!("expected ask for both sensitive paths");
        };
        assert_eq!(reqs.len(), 2);
    }

    #[test]
    fn search_patterns_flag_sensitive_targets_without_nagging_normal_globs() {
        for (tool_name, field, glob, should_ask) in [
            ("grep", "glob", "**/.npmrc", true),
            ("grep", "glob", ".aws/**", true),
            ("grep", "glob", "**/*.pem", true),
            ("grep", "glob", "**/.npmr?", true),
            ("grep", "glob", "**/.en?", true),
            ("grep", "glob", "**/.kub?", true),
            ("grep", "glob", "**/.pypir?", true),
            ("grep", "glob", "**/.netr?", true),
            ("grep", "glob", "**/.*", true),
            ("grep", "glob", "{**/.en?,README.md}", true),
            ("grep", "glob", "{**/.*,src/lib.rs}", true),
            ("grep", "glob", "sub/{.en?,main.txt}", true),
            ("grep", "glob", "{{**/.en?,foo},README.md}", true),
            ("grep", "glob", "{**/.en?,**/*}", true),
            ("grep", "glob", "{a,b", true),
            ("grep", "glob", "**/*.{rs,ts}", false),
            ("grep", "glob", "src/**/*.{ts,tsx,js,jsx}", false),
            ("grep", "glob", "src/lib.rs", false),
            ("grep", "glob", "*.rs", false),
            ("glob", "pattern", "**/*.rs", false),
            ("glob", "pattern", "src/**/*.ts", false),
            ("glob", "pattern", "**/*", false),
            ("glob", "pattern", "**/.env", true),
            ("glob", "pattern", "{**/.en?,README.md}", true),
        ] {
            let mut input = serde_json::json!({"path": "."});
            input
                .as_object_mut()
                .unwrap()
                .insert(field.into(), serde_json::json!(glob));
            let ctx = PermissionContext::new(
                tool_name,
                &input,
                Path::new("/project"),
                &[],
                ApprovalMode::Manual,
                None,
            );
            assert_eq!(
                matches!(
                    SensitiveFileAskPolicy.evaluate(&ctx),
                    PolicyDecision::Ask(_)
                ),
                should_ask,
                "unexpected decision for {tool_name} pattern {glob}"
            );
        }
    }

    #[test]
    fn sensitive_probe_paths_align_with_core_hostpaths() {
        for probe in SENSITIVE_PROBE_PATHS {
            assert!(
                has_sensitive_path_component(Path::new(probe)),
                "sensitive probe `{probe}` must be recognized by astrcode_core::hostpaths"
            );
        }
        for probe in BENIGN_PROBE_PATHS {
            assert!(
                !has_sensitive_path_component(Path::new(probe)),
                "benign probe `{probe}` must not be flagged as sensitive"
            );
        }
    }
}
