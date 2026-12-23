use astrcode_core::tool::access::{HostResource, ResourceAccess};

use super::{PermissionContext, PermissionPolicy, PolicyDecision, shell_command};

pub(super) struct ProcessResourceAskPolicy;

pub(super) fn rule_key(tool_name: &str) -> String {
    let tool_name = if tool_name == "shell_poll" {
        "shell"
    } else {
        tool_name
    };
    format!("process-resource:{tool_name}")
}

impl PermissionPolicy for ProcessResourceAskPolicy {
    fn evaluate(&self, ctx: &PermissionContext<'_>) -> PolicyDecision {
        // 进程边界已由内核 OS 沙箱兜底（Sandbox-First）时跳过前置人工进程审批，
        // 仅在 FullAccess 或未启用强制进程隔离时保留手动确认。
        if ctx.process_sandbox_enforced {
            return PolicyDecision::Pass;
        }
        if !ctx
            .resource_accesses
            .iter()
            .any(|access| matches!(access, ResourceAccess::Host(HostResource::Process)))
        {
            return PolicyDecision::Pass;
        }

        if ctx.tool_name == "shell" {
            return evaluate_shell(ctx);
        }
        if ctx.tool_name == "shell_poll" {
            return evaluate_shell_poll(ctx);
        }

        let command = ctx
            .tool_input
            .get("command")
            .or_else(|| ctx.tool_input.get("cmd"))
            .and_then(serde_json::Value::as_str)
            .filter(|command| !command.is_empty());
        let prompt = match command {
            Some(command) => format!(
                "Allow tool `{}` to run a process?\n{command}",
                ctx.tool_name
            ),
            None => format!("Allow tool `{}` to control a process?", ctx.tool_name),
        };
        PolicyDecision::ask(prompt, Some(rule_key(ctx.tool_name)))
    }
}

fn evaluate_shell(ctx: &PermissionContext<'_>) -> PolicyDecision {
    let command = ctx
        .tool_input
        .get("command")
        .or_else(|| ctx.tool_input.get("cmd"))
        .and_then(serde_json::Value::as_str)
        .filter(|command| !command.is_empty());
    let cwd = ctx
        .tool_input
        .get("cwd")
        .and_then(serde_json::Value::as_str)
        .filter(|cwd| !cwd.is_empty());

    if let Some(command) = command
        && shell_command::is_known_safe_readonly(command, ctx.working_dir, cwd)
    {
        return PolicyDecision::Pass;
    }

    let prompt = match command {
        Some(command) => format!("Allow tool `shell` to run a process?\n{command}"),
        None => "Allow tool `shell` to control a process?".into(),
    };
    PolicyDecision::ask(prompt, command.and_then(shell_command::granular_rule_key))
}

fn evaluate_shell_poll(ctx: &PermissionContext<'_>) -> PolicyDecision {
    let action = ctx
        .tool_input
        .get("action")
        .and_then(serde_json::Value::as_str);
    let has_stdin = ctx
        .tool_input
        .get("stdin")
        .and_then(serde_json::Value::as_str)
        .is_some();

    let is_kill = action == Some("kill");
    let is_close_stdin = action == Some("close_stdin");
    let is_unknown_action =
        action.is_some_and(|action| !matches!(action, "poll" | "close_stdin" | "kill"));

    // 仅当纯输出轮询（未指定 action 或 action == "poll"，且未写入 stdin）时免审批。
    if !is_kill && !is_close_stdin && !has_stdin && !is_unknown_action {
        return PolicyDecision::Pass;
    }

    let shell_id = ctx
        .tool_input
        .get("shellId")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("process");
    let (prompt, key) = if is_kill {
        (
            format!("Allow tool `shell_poll` to terminate process `{shell_id}`?"),
            Some(rule_key(ctx.tool_name)),
        )
    } else if is_close_stdin && !has_stdin {
        (
            format!("Allow tool `shell_poll` to close stdin of process `{shell_id}`?"),
            Some(rule_key(ctx.tool_name)),
        )
    } else if has_stdin {
        (
            format!("Allow tool `shell_poll` to send input to process `{shell_id}`?"),
            Some(rule_key(ctx.tool_name)),
        )
    } else {
        (
            format!(
                "Allow tool `shell_poll` to run action `{}` on process `{shell_id}`?",
                action.unwrap_or("unknown")
            ),
            None,
        )
    };
    PolicyDecision::ask(prompt, key)
}

#[cfg(test)]
mod tests {
    use astrcode_core::{
        permission::ApprovalMode,
        tool::access::{HostResource, ResourceAccess},
    };

    use super::*;

    #[test]
    fn every_process_backed_tool_requires_approval() {
        let input = serde_json::json!({"command": "cargo test"});
        let process = [ResourceAccess::host(HostResource::Process)];
        for tool_name in ["shell", "run_tests"] {
            let ctx = PermissionContext::new(
                tool_name,
                &input,
                std::path::Path::new("/tmp"),
                &process,
                ApprovalMode::Manual,
                None,
            );
            assert!(matches!(
                ProcessResourceAskPolicy.evaluate(&ctx),
                PolicyDecision::Ask(_)
            ));
        }
        assert_eq!(rule_key("shell_poll"), rule_key("shell"));
    }

    #[test]
    fn shell_auto_passes_safe_readonly_and_scopes_rule_key_for_mutations() {
        let dir = tempfile::tempdir().unwrap();
        let process = [ResourceAccess::host(HostResource::Process)];

        let readonly_input = serde_json::json!({"command": "git status"});
        let readonly_ctx = PermissionContext::new(
            "shell",
            &readonly_input,
            dir.path(),
            &process,
            ApprovalMode::Manual,
            None,
        );
        assert_eq!(
            ProcessResourceAskPolicy.evaluate(&readonly_ctx),
            PolicyDecision::Pass
        );

        let cargo_input = serde_json::json!({"command": "cargo test -p astrcode-core"});
        let cargo_ctx = PermissionContext::new(
            "shell",
            &cargo_input,
            dir.path(),
            &process,
            ApprovalMode::Manual,
            None,
        );
        assert!(matches!(
            ProcessResourceAskPolicy.evaluate(&cargo_ctx),
            PolicyDecision::Ask(ref reqs)
                if reqs.len() == 1 && reqs[0].rule_key.as_deref() == Some("shell-cmd:cargo test")
        ));

        let rm_input = serde_json::json!({"command": "rm -rf target"});
        let rm_ctx = PermissionContext::new(
            "shell",
            &rm_input,
            dir.path(),
            &process,
            ApprovalMode::Manual,
            None,
        );
        assert!(matches!(
            ProcessResourceAskPolicy.evaluate(&rm_ctx),
            PolicyDecision::Ask(ref reqs) if reqs.len() == 1 && reqs[0].rule_key.is_none()
        ));
    }

    #[test]
    fn shell_poll_passes_pure_reads_and_asks_for_kill_close_stdin_or_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let process = [ResourceAccess::host(HostResource::Process)];

        for pure_poll in [
            serde_json::json!({"shellId": "process-1", "blockUntilMs": 5000}),
            serde_json::json!({"shellId": "process-1", "action": "poll"}),
        ] {
            let ctx = PermissionContext::new(
                "shell_poll",
                &pure_poll,
                dir.path(),
                &process,
                ApprovalMode::Manual,
                None,
            );
            assert_eq!(
                ProcessResourceAskPolicy.evaluate(&ctx),
                PolicyDecision::Pass
            );
        }

        for mutating in [
            serde_json::json!({"shellId": "process-1", "action": "kill"}),
            serde_json::json!({"shellId": "process-1", "action": "close_stdin"}),
            serde_json::json!({"shellId": "process-1", "stdin": "y\n"}),
        ] {
            let ctx = PermissionContext::new(
                "shell_poll",
                &mutating,
                dir.path(),
                &process,
                ApprovalMode::Manual,
                None,
            );
            assert!(
                matches!(
                    ProcessResourceAskPolicy.evaluate(&ctx),
                    PolicyDecision::Ask(ref reqs)
                        if reqs.len() == 1
                            && reqs[0].rule_key.as_deref() == Some("process-resource:shell")
                ),
                "expected ask for mutating shell_poll: {mutating}"
            );
        }

        let unknown = serde_json::json!({"shellId": "process-1", "action": "unexpected"});
        let unknown_ctx = PermissionContext::new(
            "shell_poll",
            &unknown,
            dir.path(),
            &process,
            ApprovalMode::Manual,
            None,
        );
        assert!(matches!(
            ProcessResourceAskPolicy.evaluate(&unknown_ctx),
            PolicyDecision::Ask(ref reqs) if reqs.len() == 1 && reqs[0].rule_key.is_none()
        ));
    }

    #[test]
    fn enforced_process_sandbox_skips_upfront_process_ask_for_shell_and_process_tools() {
        let dir = tempfile::tempdir().unwrap();
        let process = [ResourceAccess::host(HostResource::Process)];

        for (tool_name, input) in [
            ("shell", serde_json::json!({"command": "cargo test"})),
            ("shell", serde_json::json!({"command": "rm -rf target"})),
            (
                "shell_poll",
                serde_json::json!({"shellId": "process-1", "action": "kill"}),
            ),
            (
                "shell_poll",
                serde_json::json!({"shellId": "process-1", "stdin": "y\n"}),
            ),
            ("run_tests", serde_json::json!({"command": "pytest"})),
        ] {
            let confined_ctx = PermissionContext::new(
                tool_name,
                &input,
                dir.path(),
                &process,
                ApprovalMode::Manual,
                None,
            )
            .with_process_sandbox_enforced(true);
            assert_eq!(
                ProcessResourceAskPolicy.evaluate(&confined_ctx),
                PolicyDecision::Pass,
                "confined process sandbox must skip upfront ask for {tool_name}: {input}"
            );

            let unconfined_ctx = PermissionContext::new(
                tool_name,
                &input,
                dir.path(),
                &process,
                ApprovalMode::Manual,
                None,
            )
            .with_process_sandbox_enforced(false);
            assert!(
                matches!(
                    ProcessResourceAskPolicy.evaluate(&unconfined_ctx),
                    PolicyDecision::Ask(_)
                ),
                "unconfined mode must still ask for {tool_name}: {input}"
            );
        }
    }
}
