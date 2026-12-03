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
        PolicyDecision::Ask {
            prompt,
            rule_key: Some(rule_key(ctx.tool_name)),
        }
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
    PolicyDecision::Ask {
        prompt,
        rule_key: command.and_then(shell_command::granular_rule_key),
    }
}

fn evaluate_shell_poll(ctx: &PermissionContext<'_>) -> PolicyDecision {
    let kill = ctx
        .tool_input
        .get("kill")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let has_stdin = ctx
        .tool_input
        .get("stdin")
        .and_then(serde_json::Value::as_str)
        .is_some();
    let close_stdin = ctx
        .tool_input
        .get("closeStdin")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    // Pure output polling reads an already-authorized session handle and does not mutate state.
    if !kill && !has_stdin && !close_stdin {
        return PolicyDecision::Pass;
    }

    let shell_id = ctx
        .tool_input
        .get("shellId")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("process");
    let prompt = if kill {
        format!("Allow tool `shell_poll` to terminate process `{shell_id}`?")
    } else {
        format!("Allow tool `shell_poll` to send input to process `{shell_id}`?")
    };
    PolicyDecision::Ask {
        prompt,
        rule_key: Some(rule_key(ctx.tool_name)),
    }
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
            let ctx = PermissionContext {
                tool_name,
                tool_input: &input,
                working_dir: std::path::Path::new("/tmp"),
                resource_accesses: &process,
                approval_mode: ApprovalMode::Manual,
                tool_selection: None,
            };
            assert!(matches!(
                ProcessResourceAskPolicy.evaluate(&ctx),
                PolicyDecision::Ask { .. }
            ));
        }
        assert_eq!(rule_key("shell_poll"), rule_key("shell"));
    }

    #[test]
    fn shell_auto_passes_safe_readonly_and_scopes_rule_key_for_mutations() {
        let dir = tempfile::tempdir().unwrap();
        let process = [ResourceAccess::host(HostResource::Process)];

        let readonly_input = serde_json::json!({"command": "git status"});
        let readonly_ctx = PermissionContext {
            tool_name: "shell",
            tool_input: &readonly_input,
            working_dir: dir.path(),
            resource_accesses: &process,
            approval_mode: ApprovalMode::Manual,
            tool_selection: None,
        };
        assert_eq!(
            ProcessResourceAskPolicy.evaluate(&readonly_ctx),
            PolicyDecision::Pass
        );

        let cargo_input = serde_json::json!({"command": "cargo test -p astrcode-core"});
        let cargo_ctx = PermissionContext {
            tool_name: "shell",
            tool_input: &cargo_input,
            working_dir: dir.path(),
            resource_accesses: &process,
            approval_mode: ApprovalMode::Manual,
            tool_selection: None,
        };
        assert!(matches!(
            ProcessResourceAskPolicy.evaluate(&cargo_ctx),
            PolicyDecision::Ask {
                rule_key: Some(ref key),
                ..
            } if key == "shell-cmd:cargo test"
        ));

        let rm_input = serde_json::json!({"command": "rm -rf target"});
        let rm_ctx = PermissionContext {
            tool_name: "shell",
            tool_input: &rm_input,
            working_dir: dir.path(),
            resource_accesses: &process,
            approval_mode: ApprovalMode::Manual,
            tool_selection: None,
        };
        assert!(matches!(
            ProcessResourceAskPolicy.evaluate(&rm_ctx),
            PolicyDecision::Ask { rule_key: None, .. }
        ));
    }

    #[test]
    fn shell_poll_passes_pure_reads_and_asks_for_kill_or_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let process = [ResourceAccess::host(HostResource::Process)];

        let poll_input = serde_json::json!({"shellId": "process-1", "blockUntilMs": 5000});
        let poll_ctx = PermissionContext {
            tool_name: "shell_poll",
            tool_input: &poll_input,
            working_dir: dir.path(),
            resource_accesses: &process,
            approval_mode: ApprovalMode::Manual,
            tool_selection: None,
        };
        assert_eq!(
            ProcessResourceAskPolicy.evaluate(&poll_ctx),
            PolicyDecision::Pass
        );

        let kill_input = serde_json::json!({"shellId": "process-1", "kill": true});
        let kill_ctx = PermissionContext {
            tool_name: "shell_poll",
            tool_input: &kill_input,
            working_dir: dir.path(),
            resource_accesses: &process,
            approval_mode: ApprovalMode::Manual,
            tool_selection: None,
        };
        assert!(matches!(
            ProcessResourceAskPolicy.evaluate(&kill_ctx),
            PolicyDecision::Ask {
                rule_key: Some(ref key),
                ..
            } if key == "process-resource:shell"
        ));
    }
}
