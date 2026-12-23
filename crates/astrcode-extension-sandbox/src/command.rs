//! `/sandbox` slash command handler for inspecting and updating the active session's host OS
//! sandbox policy and managing session containers.

use std::sync::Arc;

use astrcode_extension_sdk::{
    extension::{
        CommandAvailability, CommandContext, CommandHandler, ExtensionCall, ExtensionCommandResult,
        ExtensionError, SlashCommand,
    },
    host::{HostSandboxSetPolicyRequest, HostSandboxStatusOutput},
    sandbox::{EscalationPolicy, NetworkPolicy, SandboxMode},
};

use crate::driver::ContainerPool;

const USAGE_TEXT: &str = concat!(
    "Usage:\n",
    "  /sandbox [status]                                   Show host OS sandbox & container \
     status\n",
    "  /sandbox mode <read_only|workspace_write|full_access>\n",
    "  /sandbox network <disabled|unrestricted>\n",
    "  /sandbox escalation <never|on_failure|on_request>\n",
    "  /sandbox reset                                      Clear session sandbox overrides\n",
    "  /sandbox container status                           Inspect container runtime & active \
     pool\n",
    "  /sandbox container destroy                          Destroy this session's container"
);

pub(crate) fn slash_command_definition() -> SlashCommand {
    SlashCommand {
        name: "sandbox".into(),
        description: "Inspect or update session sandbox mode, network, escalation, and containers."
            .into(),
        args_schema: None,
        requires_idle: false,
        argument_completions: false,
        priority: 0,
        availability: CommandAvailability::AllTransports,
    }
}

pub(crate) struct SandboxCommandHandler {
    pub pool: Arc<ContainerPool>,
}

#[async_trait::async_trait]
impl CommandHandler for SandboxCommandHandler {
    async fn execute(&self, ctx: CommandContext) -> Result<ExtensionCommandResult, ExtensionError> {
        let tokens: Vec<&str> = ctx.argument().split_whitespace().collect();
        match tokens.as_slice() {
            [] | ["status"] => {
                let status = ctx.host().sandbox()?.status().await?;
                let pool_snapshot = self.pool.snapshot();
                Ok(ExtensionCommandResult::display(
                    format_full_status(&status, &pool_snapshot),
                    false,
                ))
            },
            ["mode", raw] => {
                let Some(mode) = SandboxMode::parse(raw) else {
                    return Ok(ExtensionCommandResult::display(
                        format!(
                            "Unknown sandbox mode `{raw}`. Expected: read_only, workspace_write, \
                             full_access."
                        ),
                        true,
                    ));
                };
                let updated = ctx
                    .host()
                    .sandbox()?
                    .set_policy(HostSandboxSetPolicyRequest {
                        mode: Some(mode),
                        ..Default::default()
                    })
                    .await?;
                Ok(ExtensionCommandResult::display(
                    format!(
                        "Session sandbox mode updated to `{}` (network={}, escalation={}).",
                        updated.policy.mode, updated.policy.network, updated.policy.escalation
                    ),
                    false,
                ))
            },
            ["network", raw] => {
                let Some(network) = NetworkPolicy::parse(raw) else {
                    return Ok(ExtensionCommandResult::display(
                        format!(
                            "Unknown network policy `{raw}`. Expected: disabled, unrestricted."
                        ),
                        true,
                    ));
                };
                let updated = ctx
                    .host()
                    .sandbox()?
                    .set_policy(HostSandboxSetPolicyRequest {
                        network: Some(network),
                        ..Default::default()
                    })
                    .await?;
                Ok(ExtensionCommandResult::display(
                    format!(
                        "Session sandbox network updated to `{}` (mode={}, escalation={}).",
                        updated.policy.network, updated.policy.mode, updated.policy.escalation
                    ),
                    false,
                ))
            },
            ["escalation", raw] => {
                let Some(escalation) = EscalationPolicy::parse(raw) else {
                    return Ok(ExtensionCommandResult::display(
                        format!(
                            "Unknown escalation policy `{raw}`. Expected: never, on_failure, \
                             on_request."
                        ),
                        true,
                    ));
                };
                let updated = ctx
                    .host()
                    .sandbox()?
                    .set_policy(HostSandboxSetPolicyRequest {
                        escalation: Some(escalation),
                        ..Default::default()
                    })
                    .await?;
                Ok(ExtensionCommandResult::display(
                    format!(
                        "Session sandbox escalation updated to `{}` (mode={}, network={}).",
                        updated.policy.escalation, updated.policy.mode, updated.policy.network
                    ),
                    false,
                ))
            },
            ["reset"] => {
                let updated = ctx
                    .host()
                    .sandbox()?
                    .set_policy(HostSandboxSetPolicyRequest {
                        reset: true,
                        ..Default::default()
                    })
                    .await?;
                Ok(ExtensionCommandResult::display(
                    format!(
                        "Cleared session sandbox override. Active policy: mode={}, network={}, \
                         escalation={}.",
                        updated.policy.mode, updated.policy.network, updated.policy.escalation
                    ),
                    false,
                ))
            },
            ["container", "status"] => {
                let health = self.pool.health().await;
                let snapshot = self.pool.snapshot();
                let mut lines = vec![
                    format!("Container backend: {}", snapshot.backend.as_str()),
                    format!(
                        "Backend health: {} ({})",
                        if health.available {
                            "available"
                        } else {
                            "unavailable"
                        },
                        health.detail
                    ),
                    format!("Active session containers: {}", snapshot.active_count),
                ];
                for item in &snapshot.containers {
                    lines.push(format!(
                        "  - session={} container={} workdir={} idle={}s/{}s",
                        item.session_id,
                        item.container_id,
                        item.workdir,
                        item.idle_secs,
                        item.ttl_secs
                    ));
                }
                Ok(ExtensionCommandResult::display(lines.join("\n"), false))
            },
            ["container", "destroy"] => {
                let session_id = ctx.session_id().to_string();
                match self.pool.destroy_session(&session_id).await {
                    Ok(true) => Ok(ExtensionCommandResult::display(
                        format!("Destroyed container for session `{session_id}`."),
                        false,
                    )),
                    Ok(false) => Ok(ExtensionCommandResult::display(
                        format!("No active container bound to session `{session_id}`."),
                        false,
                    )),
                    Err(error) => Ok(ExtensionCommandResult::display(
                        format!("Failed to destroy container: {error}"),
                        true,
                    )),
                }
            },
            ["help"] => Ok(ExtensionCommandResult::display(USAGE_TEXT, false)),
            _ => Ok(ExtensionCommandResult::display(USAGE_TEXT, true)),
        }
    }
}

fn format_full_status(
    status: &HostSandboxStatusOutput,
    pool: &crate::driver::ContainerPoolSnapshot,
) -> String {
    let backend = status.probe.backend.as_deref().unwrap_or("none");
    let override_tag = if status.session_override_active {
        "session override active"
    } else {
        "global default"
    };
    format!(
        "Host OS Sandbox:\n  backend: {backend} (available={})\n  mode: {} ({override_tag})\n  \
         network: {}\n  escalation: {}\n  fail_closed: {}\n  enforces: fs_writes={} \
         protected_subpaths={} denied_reads={} network={}\nContainer Sandbox:\n  backend: {}\n  \
         active containers: {}",
        status.probe.available,
        status.policy.mode,
        status.policy.network,
        status.policy.escalation,
        status.policy.fail_closed,
        status.probe.enforces_filesystem_writes,
        status.probe.enforces_protected_subpaths,
        status.probe.enforces_denied_reads,
        status.probe.enforces_network_isolation,
        pool.backend.as_str(),
        pool.active_count
    )
}
