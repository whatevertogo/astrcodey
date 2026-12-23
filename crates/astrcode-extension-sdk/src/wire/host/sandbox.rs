use astrcode_core::sandbox::{EscalationPolicy, NetworkPolicy, SandboxMode};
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

/// Output of `astrcode.sandbox.status` and `astrcode.sandbox.set_policy`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSandboxStatusOutput {
    pub policy: HostSandboxPolicyOutput,
    pub probe: HostSandboxProbeOutput,
    pub session_override_active: bool,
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
        for root in &self.extra_writable_roots {
            let trimmed = root.trim();
            if trimmed.is_empty() || trimmed.contains('\0') {
                return Err(
                    "extra_writable_roots entries must be non-empty paths without NUL bytes".into(),
                );
            }
            let expanded = astrcode_core::hostpaths::expand_home_dir(trimmed);
            if !expanded.is_absolute() {
                return Err(format!(
                    "extra_writable_roots entry `{root}` must be an absolute or `~`-prefixed path"
                ));
            }
        }
        Ok(())
    }
}
