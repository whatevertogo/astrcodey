//! 内置轻量级权限策略：工具选择边界、Yolo 放行、不透明资源审批与兜底放行。

use astrcode_core::{permission::ApprovalMode, tool::access::ResourceAccess};

use super::{PermissionContext, PermissionPolicy, PolicyDecision};

pub(super) struct SessionToolSelectionPolicy;

impl PermissionPolicy for SessionToolSelectionPolicy {
    fn evaluate(&self, ctx: &PermissionContext<'_>) -> PolicyDecision {
        let Some(selection) = ctx.tool_selection else {
            return PolicyDecision::Pass;
        };
        if selection.allows(ctx.tool_name) {
            return PolicyDecision::Pass;
        }
        PolicyDecision::Deny {
            reason: format!(
                "Tool '{}' is outside this session's selection",
                ctx.tool_name
            ),
        }
    }
}

pub(super) struct YoloModeApprovePolicy;

impl PermissionPolicy for YoloModeApprovePolicy {
    fn evaluate(&self, ctx: &PermissionContext<'_>) -> PolicyDecision {
        if ctx.approval_mode == ApprovalMode::Yolo {
            PolicyDecision::Allow
        } else {
            PolicyDecision::Pass
        }
    }
}

pub(super) struct OpaqueResourceAskPolicy;

impl PermissionPolicy for OpaqueResourceAskPolicy {
    fn evaluate(&self, ctx: &PermissionContext<'_>) -> PolicyDecision {
        if ctx
            .resource_accesses
            .iter()
            .any(|access| matches!(access, ResourceAccess::Opaque))
        {
            return PolicyDecision::ask(
                format!(
                    "Tool `{}` may perform external side effects that AstrCode cannot scope",
                    ctx.tool_name
                ),
                Some(format!("opaque-resource:{}", ctx.tool_name)),
            );
        }
        PolicyDecision::Pass
    }
}

/// manual 模式兜底：未命中更具体策略的工具默认放行。
///
/// shell / 敏感路径 / 不透明副作用等由更高优先级策略单独 Ask。
pub(super) struct FallbackAllowPolicy;

impl PermissionPolicy for FallbackAllowPolicy {
    fn evaluate(&self, _ctx: &PermissionContext<'_>) -> PolicyDecision {
        PolicyDecision::Allow
    }
}
