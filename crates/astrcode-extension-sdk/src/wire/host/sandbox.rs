use astrcode_core::{
    permission::ApprovalMode,
    sandbox::{EscalationPolicy, NetworkPolicy, SandboxMode},
};
use serde::{Deserialize, Serialize};

use crate::wire::ValidateHostRequest;

/// Host OS sandbox backend capability report.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSandboxProbeOutput {
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    pub enforces_filesystem_writes: bool,
    pub enforces_protected_subpaths: bool,
    pub enforces_denied_reads: bool,
    pub enforces_network_isolation: bool,
    pub detail: String,
}

/// Wire projection of the active sandbox policy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSandboxPolicyOutput {
    pub mode: SandboxMode,
    pub network: NetworkPolicy,
    pub escalation: EscalationPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub extra_writable_roots: Vec<String>,
    #[serde(default)]
    pub protected_readonly_subpaths: Vec<String>,
    #[serde(default)]
    pub denied_read_paths: Vec<String>,
    pub fail_closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

/// Wire projection of persisted host global `[sandbox]` and `runtime.approvalMode` defaults.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSandboxGlobalConfigOutput {
    pub approval_mode: ApprovalMode,
    pub mode: SandboxMode,
    pub network: NetworkPolicy,
    pub escalation: EscalationPolicy,
    #[serde(default)]
    pub writable_roots: Vec<String>,
    #[serde(default)]
    pub protected_subpaths: Vec<String>,
    #[serde(default)]
    pub denied_read_paths: Vec<String>,
    pub fail_closed: bool,
}

/// Output of `astrcode.sandbox.status`, `astrcode.sandbox.set_policy`, and
/// `astrcode.sandbox.update_config`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSandboxStatusOutput {
    pub policy: HostSandboxPolicyOutput,
    pub probe: HostSandboxProbeOutput,
    pub session_override_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_config: Option<HostSandboxGlobalConfigOutput>,
}

/// Request payload for `astrcode.sandbox.set_policy`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSandboxSetPolicyRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SandboxMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation: Option<EscalationPolicy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_writable_roots: Vec<String>,
    #[serde(default)]
    pub reset: bool,
}

/// Request payload for `astrcode.sandbox.update_config` (persists host global `[sandbox]` and
/// `runtime.approvalMode` into `config.toml`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSandboxUpdateGlobalConfigRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<ApprovalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SandboxMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation: Option<EscalationPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writable_roots: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_subpaths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denied_read_paths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fail_closed: Option<bool>,
}

fn validate_absolute_or_tilde_paths(field: &str, entries: &[String]) -> Result<(), String> {
    for raw in entries {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(format!(
                "{field} entries must be non-empty paths without NUL bytes"
            ));
        }
        let expanded = astrcode_core::hostpaths::expand_home_dir(trimmed);
        if !expanded.is_absolute() {
            return Err(format!(
                "{field} entry `{raw}` must be an absolute or `~`-prefixed path"
            ));
        }
    }
    Ok(())
}

impl ValidateHostRequest for HostSandboxSetPolicyRequest {
    fn validate(&self) -> Result<(), String> {
        if self.reset
            && (self.mode.is_some()
                || self.network.is_some()
                || self.escalation.is_some()
                || !self.extra_writable_roots.is_empty())
        {
            return Err(
                "reset cannot be combined with explicit mode, network, escalation, or \
                 extra_writable_roots"
                    .into(),
            );
        }
        validate_absolute_or_tilde_paths("extra_writable_roots", &self.extra_writable_roots)
    }
}

impl ValidateHostRequest for HostSandboxUpdateGlobalConfigRequest {
    fn validate(&self) -> Result<(), String> {
        if let Some(roots) = &self.writable_roots {
            validate_absolute_or_tilde_paths("writable_roots", roots)?;
        }
        if let Some(denied) = &self.denied_read_paths {
            validate_absolute_or_tilde_paths("denied_read_paths", denied)?;
        }
        if let Some(subpaths) = &self.protected_subpaths {
            for raw in subpaths {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.contains('\0') {
                    return Err(
                        "protected_subpaths entries must be non-empty relative paths".into(),
                    );
                }
                let path = std::path::Path::new(trimmed);
                if path.is_absolute()
                    || path
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return Err(format!(
                        "protected_subpaths entry `{raw}` must be a workspace-relative path \
                         without `..`"
                    ));
                }
            }
        }
        Ok(())
    }
}
