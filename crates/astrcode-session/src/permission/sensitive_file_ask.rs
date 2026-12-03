use std::collections::BTreeSet;

use astrcode_core::hostpaths::{
    has_sensitive_path_component, pattern_explicitly_targets_sensitive_path,
};
use globset::GlobBuilder;

use super::{
    PermissionContext, PermissionPolicy, PermissionRequirement, PolicyDecision,
    paths::path_for_matching,
};

/// 代表性敏感路径探针，用于识别通过通配符混淆（如 `**/.npmr?`、`**/.en?`、`**/.*`）
/// 仅瞄准敏感文件的搜索模式，同时避免把 `**/*.rs`、`*.ts`、`**/*` 等常规搜索误判为敏感。
const SENSITIVE_PROBE_PATHS: &[&str] = &[
    ".env",
    ".env.local",
    "sub/.env",
    "sub/.env.production",
    ".git/config",
    "sub/.git/HEAD",
    ".ssh/id_rsa",
    "sub/.ssh/id_ed25519",
    ".aws/credentials",
    ".azure/config",
    ".gcloud/credentials.json",
    ".gitconfig",
    ".npmrc",
    "sub/.npmrc",
    "credentials.json",
    "sub/credentials.yaml",
    "secret.yaml",
    "sub/secret_token.txt",
    "cert.pem",
    "sub/server.key",
    "id_rsa",
    "id_ed25519",
];

const BENIGN_PROBE_PATHS: &[&str] = &["src/lib.rs", "README.md", "package.json", "sub/main.txt"];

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
            ("grep", "glob", "**/.*", true),
            ("grep", "glob", "src/lib.rs", false),
            ("grep", "glob", "*.rs", false),
            ("glob", "pattern", "**/*.rs", false),
            ("glob", "pattern", "src/**/*.ts", false),
            ("glob", "pattern", "**/*", false),
            ("glob", "pattern", "**/.env", true),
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
}
