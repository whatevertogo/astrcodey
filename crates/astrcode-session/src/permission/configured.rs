use astrcode_core::permission::PermissionRule;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use super::{
    PermissionContext, PermissionPolicy, PermissionRequirement, PolicyDecision,
    paths::path_matches_glob,
};

/// 用户配置规则策略：deny / allow / ask 共享同一匹配逻辑，仅决策与优先级不同。
pub(super) struct ConfiguredPolicy {
    rules: Vec<CompiledRule>,
    effect: ConfiguredEffect,
}

/// 规则命中后的决策类型。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ConfiguredEffect {
    Deny,
    Allow,
    Ask,
}

enum PathMatcher {
    Any,
    Compiled { raw: String, globset: GlobSet },
    Invalid { raw: String, error: String },
}

struct CompiledRule {
    tool: String,
    pattern: Option<String>,
    path: PathMatcher,
}

impl ConfiguredPolicy {
    pub(super) fn new(rules: &[PermissionRule], effect: ConfiguredEffect) -> Self {
        Self {
            rules: compile_rules(rules),
            effect,
        }
    }
}

fn compile_rules(rules: &[PermissionRule]) -> Vec<CompiledRule> {
    rules
        .iter()
        .map(|rule| {
            let path = match rule.path.as_deref() {
                None => PathMatcher::Any,
                Some(raw) => match build_globset(raw) {
                    Ok(globset) => PathMatcher::Compiled {
                        raw: raw.to_string(),
                        globset,
                    },
                    Err(error) => {
                        tracing::warn!(
                            tool = %rule.tool,
                            path_glob = %raw,
                            %error,
                            "invalid permission rule path glob; failing closed"
                        );
                        PathMatcher::Invalid {
                            raw: raw.to_string(),
                            error: error.to_string(),
                        }
                    },
                },
            };
            CompiledRule {
                tool: rule.tool.clone(),
                pattern: rule.pattern.clone(),
                path,
            }
        })
        .collect()
}

fn build_globset(pattern: &str) -> Result<GlobSet, globset::Error> {
    let glob = GlobBuilder::new(pattern)
        .case_insensitive(cfg!(any(windows, target_os = "macos")))
        .build()?;
    GlobSetBuilder::new().add(glob).build()
}

enum RuleMatch<'a> {
    NoMatch,
    Matched,
    InvalidGlob { raw: &'a str, error: &'a str },
}

fn rule_matches<'a>(
    rule: &'a CompiledRule,
    ctx: &PermissionContext<'_>,
    serialized_input: &mut Option<String>,
) -> RuleMatch<'a> {
    if rule.tool != ctx.tool_name && rule.tool != "*" {
        return RuleMatch::NoMatch;
    }
    if let Some(pattern) = &rule.pattern {
        let haystack = serialized_input.get_or_insert_with(|| ctx.tool_input.to_string());
        if !haystack.contains(pattern) {
            return RuleMatch::NoMatch;
        }
    }
    match &rule.path {
        PathMatcher::Any => RuleMatch::Matched,
        PathMatcher::Compiled { globset, .. } => {
            let paths = ctx.paths();
            if paths.is_empty() {
                return RuleMatch::NoMatch;
            }
            if paths
                .iter()
                .any(|path| path_matches_glob(path, ctx.working_dir, globset))
            {
                RuleMatch::Matched
            } else {
                RuleMatch::NoMatch
            }
        },
        PathMatcher::Invalid { raw, error } => RuleMatch::InvalidGlob { raw, error },
    }
}

fn ask_rule_key(rule: &CompiledRule) -> String {
    let mut key = format!("configured:{}", rule.tool);
    if let Some(pattern) = &rule.pattern {
        key.push_str("|pattern=");
        key.push_str(pattern);
    }
    if let PathMatcher::Compiled { raw, .. } = &rule.path {
        key.push_str("|path=");
        key.push_str(raw);
    }
    key
}

impl PermissionPolicy for ConfiguredPolicy {
    fn evaluate(&self, ctx: &PermissionContext<'_>) -> PolicyDecision {
        let mut serialized_input = None;
        let mut ask_requirements = Vec::new();

        for rule in &self.rules {
            match rule_matches(rule, ctx, &mut serialized_input) {
                RuleMatch::NoMatch => {},
                RuleMatch::InvalidGlob { raw, error } => match self.effect {
                    // 非法 glob 必须 fail-closed：allow 永不命中，deny/ask 保守拦截。
                    ConfiguredEffect::Allow => {},
                    ConfiguredEffect::Deny => {
                        return PolicyDecision::Deny {
                            reason: format!(
                                "Denied because user deny rule for `{}` has invalid path glob \
                                 `{raw}`: {error}",
                                ctx.tool_name
                            ),
                        };
                    },
                    ConfiguredEffect::Ask => ask_requirements.push(PermissionRequirement {
                        prompt: format!(
                            "User ask rule for `{}` has invalid path glob `{raw}` ({error}); \
                             allow anyway?",
                            ctx.tool_name
                        ),
                        rule_key: None,
                    }),
                },
                RuleMatch::Matched => match self.effect {
                    ConfiguredEffect::Deny => {
                        return PolicyDecision::Deny {
                            reason: format!("Denied by user rule for tool `{}`", ctx.tool_name),
                        };
                    },
                    ConfiguredEffect::Allow => return PolicyDecision::Allow,
                    ConfiguredEffect::Ask => ask_requirements.push(PermissionRequirement {
                        prompt: format!("User rule requires approval for tool `{}`", ctx.tool_name),
                        rule_key: Some(ask_rule_key(rule)),
                    }),
                },
            }
        }

        if ask_requirements.is_empty() {
            PolicyDecision::Pass
        } else {
            PolicyDecision::Ask(ask_requirements)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use astrcode_core::{
        permission::{ApprovalMode, PermissionRule},
        tool::access::ResourceAccess,
    };

    use super::*;

    #[test]
    fn invalid_path_glob_fails_closed_for_allow_deny_and_ask() {
        let input = serde_json::json!({"path": "src/lib.rs"});
        let ctx = PermissionContext::new(
            "write",
            &input,
            Path::new("/project"),
            &[],
            ApprovalMode::Manual,
            None,
        );
        let bad_rule = PermissionRule {
            tool: "write".into(),
            pattern: None,
            path: Some("docs/[unterminated".into()),
        };

        assert_eq!(
            ConfiguredPolicy::new(std::slice::from_ref(&bad_rule), ConfiguredEffect::Allow)
                .evaluate(&ctx),
            PolicyDecision::Pass
        );
        assert!(matches!(
            ConfiguredPolicy::new(std::slice::from_ref(&bad_rule), ConfiguredEffect::Deny)
                .evaluate(&ctx),
            PolicyDecision::Deny { .. }
        ));
        assert!(matches!(
            ConfiguredPolicy::new(std::slice::from_ref(&bad_rule), ConfiguredEffect::Ask)
                .evaluate(&ctx),
            PolicyDecision::Ask(ref reqs) if reqs.len() == 1 && reqs[0].rule_key.is_none()
        ));
    }

    #[test]
    fn path_rules_cover_plan_resources_normalized_paths_and_distinct_ask_keys() {
        let patch_input =
            serde_json::json!({"patch": "--- a/config/prod.toml\n+++ b/config/prod.toml"});
        let resources = [ResourceAccess::write_file("./src/../config/prod.toml")];
        let ctx = PermissionContext::new(
            "patch",
            &patch_input,
            Path::new("/project"),
            &resources,
            ApprovalMode::Manual,
            None,
        );
        let deny_policy = ConfiguredPolicy::new(
            &[PermissionRule {
                tool: "patch".into(),
                pattern: None,
                path: Some("config/*".into()),
            }],
            ConfiguredEffect::Deny,
        );
        assert!(matches!(
            deny_policy.evaluate(&ctx),
            PolicyDecision::Deny { .. }
        ));

        let ask_policy = ConfiguredPolicy::new(
            &[
                PermissionRule {
                    tool: "patch".into(),
                    pattern: None,
                    path: Some("config/*".into()),
                },
                PermissionRule {
                    tool: "patch".into(),
                    pattern: Some("prod".into()),
                    path: None,
                },
            ],
            ConfiguredEffect::Ask,
        );
        let PolicyDecision::Ask(reqs) = ask_policy.evaluate(&ctx) else {
            panic!("expected both ask rules to match");
        };
        assert_eq!(reqs.len(), 2);
        assert_ne!(reqs[0].rule_key, reqs[1].rule_key);
    }
}
