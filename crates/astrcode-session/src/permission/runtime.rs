use std::path::{Path, PathBuf};

use astrcode_core::{
    permission::ApprovalMode,
    tool::{SessionToolSelection, access::ResourceAccess},
};

use super::{ApprovalHistoryStore, RequirementMemoryDecision, paths::extract_permission_paths};

/// 权限策略的评估结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PolicyDecision {
    Allow,
    Deny {
        reason: String,
    },
    /// 一条策略可产出多个独立审批要求，避免前置 `AllowAlways` 遮蔽同次调用的其余目标。
    Ask(Vec<PermissionRequirement>),
    /// 当前策略不决策，交给下一条。
    Pass,
}

impl PolicyDecision {
    pub(super) fn ask(prompt: String, rule_key: Option<String>) -> Self {
        Self::Ask(vec![PermissionRequirement { prompt, rule_key }])
    }
}

/// 整条权限链完成评估后的审批要求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PermissionRequirement {
    pub prompt: String,
    pub rule_key: Option<String>,
}

/// 整条权限链的终态；与单条策略可返回 `Pass` 的结果分开。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PermissionResolution {
    Allow,
    Deny {
        reason: String,
    },
    Ask {
        requirements: Vec<PermissionRequirement>,
    },
}

/// 传给权限策略的 session 运行时上下文。
///
/// `paths` 在构造时从 `resource_accesses`（`ResourceAccess::File`）与 `tool_input`
/// 一次性提取并去重，避免各策略重复遍历 JSON 或遗漏 `patch` 等仅通过 `ToolPlan` 声明路径的工具。
#[derive(Debug, Clone)]
pub(crate) struct PermissionContext<'a> {
    pub tool_name: &'a str,
    pub tool_input: &'a serde_json::Value,
    pub working_dir: &'a Path,
    pub resource_accesses: &'a [ResourceAccess],
    pub approval_mode: ApprovalMode,
    pub process_sandbox_enforced: bool,
    pub tool_selection: Option<&'a SessionToolSelection>,
    paths: Vec<PathBuf>,
}

impl<'a> PermissionContext<'a> {
    pub(crate) fn new(
        tool_name: &'a str,
        tool_input: &'a serde_json::Value,
        working_dir: &'a Path,
        resource_accesses: &'a [ResourceAccess],
        approval_mode: ApprovalMode,
        tool_selection: Option<&'a SessionToolSelection>,
    ) -> Self {
        let paths = extract_permission_paths(tool_input, resource_accesses);
        Self {
            tool_name,
            tool_input,
            working_dir,
            resource_accesses,
            approval_mode,
            process_sandbox_enforced: false,
            tool_selection,
            paths,
        }
    }

    pub(crate) fn with_process_sandbox_enforced(mut self, enforced: bool) -> Self {
        self.process_sandbox_enforced = enforced;
        self
    }

    pub(super) fn paths(&self) -> &[PathBuf] {
        &self.paths
    }
}

pub(crate) trait PermissionPolicy: Send + Sync {
    fn evaluate(&self, ctx: &PermissionContext<'_>) -> PolicyDecision;
}

/// 按声明顺序评估；会话记忆只结算产生它的单个 Ask，不能跳过同一策略或后续策略的其余要求。
///
/// 静态拒绝段（`pre_hook_denies`）先于扩展 `PreToolUse` 钩子运行；其余策略按声明顺序累积 Ask，
/// `DenyAlways` 与未初始化记忆在所有模式（含 Yolo）下均 fail-closed 拒绝，Allow 结束评估并提交
/// 累积结果。没有 terminal Allow 的策略链拒绝执行。
pub(crate) struct PermissionChain {
    pre_hook_denies: Vec<Box<dyn PermissionPolicy>>,
    policies: Vec<Box<dyn PermissionPolicy>>,
}

impl PermissionChain {
    #[cfg(test)]
    pub(crate) fn new(policies: Vec<Box<dyn PermissionPolicy>>) -> Self {
        Self {
            pre_hook_denies: Vec::new(),
            policies,
        }
    }

    pub(crate) fn with_pre_hook_denies(
        pre_hook_denies: Vec<Box<dyn PermissionPolicy>>,
        policies: Vec<Box<dyn PermissionPolicy>>,
    ) -> Self {
        Self {
            pre_hook_denies,
            policies,
        }
    }

    /// 评估应在 `PreToolUse` 钩子之前拦截的静态拒绝策略（`permissions.deny` 与会话工具选择边界）。
    pub(crate) fn check_static_deny(&self, ctx: &PermissionContext<'_>) -> Option<String> {
        for policy in &self.pre_hook_denies {
            if let PolicyDecision::Deny { reason } = policy.evaluate(ctx) {
                return Some(reason);
            }
        }
        None
    }

    /// 评估静态拒绝之后的剩余权限链（要求 `history` 已初始化，否则 fail-closed）。
    pub(crate) fn decide_post_hook(
        &self,
        ctx: &PermissionContext<'_>,
        history: &ApprovalHistoryStore,
    ) -> PermissionResolution {
        if !history.is_initialized() {
            return PermissionResolution::Deny {
                reason: "session approval history was used before initialization".into(),
            };
        }
        let mut requirements = Vec::new();
        for policy in &self.policies {
            match policy.evaluate(ctx) {
                PolicyDecision::Ask(policy_requirements) => {
                    for requirement in policy_requirements {
                        match history.resolve_requirement(
                            requirement.rule_key.as_deref(),
                            ctx.approval_mode,
                            None,
                        ) {
                            RequirementMemoryDecision::Deny { reason } => {
                                return PermissionResolution::Deny { reason };
                            },
                            RequirementMemoryDecision::Allow => {},
                            RequirementMemoryDecision::Ask => {
                                requirements.push(requirement);
                            },
                        }
                    }
                },
                PolicyDecision::Deny { reason } => {
                    return PermissionResolution::Deny { reason };
                },
                PolicyDecision::Allow if requirements.is_empty() => {
                    return PermissionResolution::Allow;
                },
                PolicyDecision::Allow => {
                    return PermissionResolution::Ask { requirements };
                },
                PolicyDecision::Pass => {},
            }
        }
        PermissionResolution::Deny {
            reason: "permission chain has no terminal allow policy".into(),
        }
    }

    #[cfg(test)]
    pub(crate) fn decide(
        &self,
        ctx: &PermissionContext<'_>,
        history: &ApprovalHistoryStore,
    ) -> PermissionResolution {
        if let Some(reason) = self.check_static_deny(ctx) {
            return PermissionResolution::Deny { reason };
        }
        self.decide_post_hook(ctx, history)
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::permission::ApprovalDecision;

    use super::*;

    struct FixedPolicy {
        decision: PolicyDecision,
    }

    impl PermissionPolicy for FixedPolicy {
        fn evaluate(&self, _ctx: &PermissionContext<'_>) -> PolicyDecision {
            self.decision.clone()
        }
    }

    fn empty_ctx(input: &serde_json::Value) -> PermissionContext<'_> {
        PermissionContext::new(
            "shell",
            input,
            Path::new("/tmp"),
            &[],
            ApprovalMode::Manual,
            None,
        )
    }

    #[test]
    fn asks_accumulate_until_terminal_allow_and_deny_overrides() {
        let input = serde_json::json!({});
        let chain = PermissionChain::new(vec![
            Box::new(FixedPolicy {
                decision: PolicyDecision::Pass,
            }),
            Box::new(FixedPolicy {
                decision: PolicyDecision::ask("first".into(), Some("first-rule".into())),
            }),
            Box::new(FixedPolicy {
                decision: PolicyDecision::ask("second".into(), None),
            }),
            Box::new(FixedPolicy {
                decision: PolicyDecision::Allow,
            }),
            Box::new(FixedPolicy {
                decision: PolicyDecision::Deny {
                    reason: "after terminal allow".into(),
                },
            }),
        ]);
        let history = ApprovalHistoryStore::in_memory_ready();
        assert_eq!(
            chain.decide(&empty_ctx(&input), &history),
            PermissionResolution::Ask {
                requirements: vec![
                    PermissionRequirement {
                        prompt: "first".into(),
                        rule_key: Some("first-rule".into()),
                    },
                    PermissionRequirement {
                        prompt: "second".into(),
                        rule_key: None,
                    },
                ],
            }
        );

        let chain = PermissionChain::new(vec![
            Box::new(FixedPolicy {
                decision: PolicyDecision::ask("first".into(), None),
            }),
            Box::new(FixedPolicy {
                decision: PolicyDecision::Deny {
                    reason: "blocked".into(),
                },
            }),
            Box::new(FixedPolicy {
                decision: PolicyDecision::Allow,
            }),
        ]);
        assert_eq!(
            chain.decide(&empty_ctx(&input), &history),
            PermissionResolution::Deny {
                reason: "blocked".into(),
            }
        );

        let chain = PermissionChain::new(vec![Box::new(FixedPolicy {
            decision: PolicyDecision::Pass,
        })]);
        assert!(matches!(
            chain.decide(&empty_ctx(&input), &ApprovalHistoryStore::in_memory_ready()),
            PermissionResolution::Deny { .. }
        ));
    }

    #[test]
    fn uninitialized_approval_history_fails_closed() {
        let input = serde_json::json!({});
        let chain = PermissionChain::new(vec![Box::new(FixedPolicy {
            decision: PolicyDecision::Allow,
        })]);
        let uninitialized = ApprovalHistoryStore::default();
        assert!(matches!(
            chain.decide(&empty_ctx(&input), &uninitialized),
            PermissionResolution::Deny { ref reason } if reason.contains("before initialization")
        ));
    }

    #[tokio::test]
    async fn remembered_approval_skips_only_its_rule_even_within_single_policy() {
        let input = serde_json::json!({});
        let chain = PermissionChain::new(vec![
            Box::new(FixedPolicy {
                decision: PolicyDecision::Ask(vec![
                    PermissionRequirement {
                        prompt: "first".into(),
                        rule_key: Some("first-rule".into()),
                    },
                    PermissionRequirement {
                        prompt: "second".into(),
                        rule_key: Some("second-rule".into()),
                    },
                ]),
            }),
            Box::new(FixedPolicy {
                decision: PolicyDecision::Allow,
            }),
        ]);
        let history = ApprovalHistoryStore::default();
        history.ensure_loaded(None).await.unwrap();
        history
            .record_decision(Some("first-rule"), ApprovalDecision::AllowAlways)
            .await
            .unwrap();
        assert!(matches!(
            chain.decide(&empty_ctx(&input), &history),
            PermissionResolution::Ask { requirements }
                if requirements == vec![PermissionRequirement {
                    prompt: "second".into(),
                    rule_key: Some("second-rule".into()),
                }]
        ));

        history
            .record_decision(Some("second-rule"), ApprovalDecision::DenyAlways)
            .await
            .unwrap();
        assert!(matches!(
            chain.decide(&empty_ctx(&input), &history),
            PermissionResolution::Deny { .. }
        ));
    }
}
