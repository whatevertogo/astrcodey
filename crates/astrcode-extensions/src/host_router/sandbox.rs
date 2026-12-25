//! Host-side sandbox policy store and `astrcode.sandbox.*` RPC group.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, OnceLock},
};

use arc_swap::ArcSwap;
use astrcode_core::{
    hostpaths::expand_home_dir,
    runtime_ports::{
        HostSandboxConfigError, HostSandboxConfigPort, HostSandboxConfigSnapshot,
        HostSandboxConfigUpdate, SessionSandboxProvider,
    },
    sandbox::{SandboxPolicy, SandboxPolicyOverride, SandboxSettings},
};
use astrcode_extension_sdk::{
    host::{
        HostOperation, HostSandboxGlobalConfigOutput, HostSandboxPolicyOutput,
        HostSandboxProbeOutput, HostSandboxSetPolicyRequest, HostSandboxStatusOutput,
        HostSandboxUpdateGlobalConfigRequest,
        internal::{HostOperationGroup, operations},
    },
    wire::{ErrorPayload, WireErrorCode},
};
use astrcode_infra::sandbox::{OsSandboxProbe, probe_os_sandbox};
use parking_lot::Mutex;

use super::{HostPayload, InvokeContext, route_ops};

/// Shared store holding global resolved `[sandbox]` settings and per-session runtime overrides.
///
/// Implements [`SessionSandboxProvider`] so `astrcode-session` can query session overrides without
/// depending on `astrcode-extensions`.
pub struct SessionSandboxStore {
    settings: ArcSwap<SandboxSettings>,
    overrides: Mutex<HashMap<String, SandboxPolicyOverride>>,
}

impl Default for SessionSandboxStore {
    fn default() -> Self {
        Self::new(SandboxSettings::default())
    }
}

impl SessionSandboxStore {
    pub fn new(settings: SandboxSettings) -> Self {
        Self {
            settings: ArcSwap::from_pointee(settings),
            overrides: Mutex::new(HashMap::new()),
        }
    }

    pub fn settings(&self) -> Arc<SandboxSettings> {
        self.settings.load_full()
    }

    pub fn update_settings(&self, settings: SandboxSettings) {
        self.settings.store(Arc::new(settings));
    }

    pub fn set_override(&self, session_id: &str, override_: SandboxPolicyOverride) {
        self.overrides
            .lock()
            .insert(session_id.to_owned(), override_);
    }

    pub fn clear_override(&self, session_id: &str) {
        self.overrides.lock().remove(session_id);
    }

    pub fn cleanup_session(&self, session_id: &str) {
        self.clear_override(session_id);
    }

    fn apply_request(
        &self,
        session_id: &str,
        request: HostSandboxSetPolicyRequest,
    ) -> SandboxPolicyOverride {
        if request.reset {
            self.clear_override(session_id);
            return SandboxPolicyOverride::default();
        }
        let mut guard = self.overrides.lock();
        let entry = guard.entry(session_id.to_owned()).or_default();
        if let Some(mode) = request.mode {
            entry.mode = Some(mode);
        }
        if let Some(network) = request.network {
            entry.network = Some(network);
        }
        if let Some(escalation) = request.escalation {
            entry.escalation = Some(escalation);
        }
        if !request.extra_writable_roots.is_empty() {
            for raw in request.extra_writable_roots {
                let expanded = expand_home_dir(raw.trim());
                if !entry.extra_writable_roots.contains(&expanded) {
                    entry.extra_writable_roots.push(expanded);
                }
            }
        }
        entry.clone()
    }
}

impl SessionSandboxProvider for SessionSandboxStore {
    fn sandbox_override(&self, session_id: &str) -> Option<SandboxPolicyOverride> {
        self.overrides.lock().get(session_id).cloned()
    }
}

pub(super) struct SandboxGroup {
    store: Arc<SessionSandboxStore>,
    default_working_dir: Option<String>,
    probe_cache: OnceLock<OsSandboxProbe>,
    config_port: OnceLock<Arc<dyn HostSandboxConfigPort>>,
}

impl SandboxGroup {
    pub(super) fn new(
        store: Arc<SessionSandboxStore>,
        default_working_dir: Option<String>,
    ) -> Self {
        Self {
            store,
            default_working_dir,
            probe_cache: OnceLock::new(),
            config_port: OnceLock::new(),
        }
    }

    pub(super) fn bind_config_port(&self, port: Arc<dyn HostSandboxConfigPort>) {
        let _ = self.config_port.set(port);
    }

    pub(super) fn store(&self) -> Arc<SessionSandboxStore> {
        Arc::clone(&self.store)
    }

    pub(super) fn cleanup_session(&self, session_id: &str) {
        self.store.cleanup_session(session_id);
    }

    pub(super) async fn invoke(
        &self,
        operation: HostOperation,
        input: HostPayload,
        context: &InvokeContext,
    ) -> Result<HostPayload, ErrorPayload> {
        let working_dir = context
            .working_dir
            .as_deref()
            .or(self.default_working_dir.as_deref());
        route_ops!(
            operation,
            input,
            HostOperationGroup::Sandbox,
            SandboxStatus => operations::SandboxStatus => |_| async move {
                Ok(self
                    .build_status_output(context.session_id.as_deref(), working_dir)
                    .await)
            },
            SandboxSetPolicy => operations::SandboxSetPolicy => |request| async move {
                let session_id = context.require_session_id(operation)?;
                self.store.apply_request(session_id, request);
                Ok(self
                    .build_status_output(Some(session_id), working_dir)
                    .await)
            },
            SandboxUpdateConfig => operations::SandboxUpdateConfig => |request: HostSandboxUpdateGlobalConfigRequest| async move {
                let Some(port) = self.config_port.get() else {
                    return Err(ErrorPayload::new(
                        WireErrorCode::BackendUnavailable,
                        "host global sandbox config persistence is unavailable in this runtime",
                    ));
                };
                let patch = HostSandboxConfigUpdate {
                    approval_mode: request.approval_mode,
                    mode: request.mode,
                    network: request.network,
                    escalation: request.escalation,
                    writable_roots: request.writable_roots,
                    protected_subpaths: request.protected_subpaths,
                    denied_read_paths: request.denied_read_paths,
                    fail_closed: request.fail_closed,
                };
                let updated_snapshot = port
                    .update(patch)
                    .await
                    .map_err(sandbox_config_error_to_wire)?;
                Ok(self
                    .build_status_output_with_global(
                        context.session_id.as_deref(),
                        working_dir,
                        Some(updated_snapshot),
                    ))
            },
        )
    }

    fn probe(&self) -> &OsSandboxProbe {
        self.probe_cache.get_or_init(probe_os_sandbox)
    }

    async fn build_status_output(
        &self,
        session_id: Option<&str>,
        working_dir: Option<&str>,
    ) -> HostSandboxStatusOutput {
        let global_snapshot = match self.config_port.get() {
            Some(port) => port.snapshot().await,
            None => None,
        };
        self.build_status_output_with_global(session_id, working_dir, global_snapshot)
    }

    fn build_status_output_with_global(
        &self,
        session_id: Option<&str>,
        working_dir: Option<&str>,
        global_snapshot: Option<HostSandboxConfigSnapshot>,
    ) -> HostSandboxStatusOutput {
        let settings = self.store.settings();
        let session_override = session_id.and_then(|id| self.store.sandbox_override(id));
        let session_override_active = session_override.is_some();

        let policy_output = if let Some(dir) = working_dir {
            let resolved =
                SandboxPolicy::resolve(&settings, PathBuf::from(dir), session_override.as_ref());
            policy_to_wire(&resolved, true)
        } else {
            let resolved =
                SandboxPolicy::resolve(&settings, PathBuf::new(), session_override.as_ref());
            policy_to_wire(&resolved, false)
        };

        HostSandboxStatusOutput {
            policy: policy_output,
            probe: probe_to_wire(self.probe()),
            session_override_active,
            global_config: global_snapshot.map(global_config_to_wire),
        }
    }
}

fn sandbox_config_error_to_wire(error: HostSandboxConfigError) -> ErrorPayload {
    let code = match &error {
        HostSandboxConfigError::Unavailable(_) => WireErrorCode::BackendUnavailable,
        HostSandboxConfigError::InvalidInput(_) => WireErrorCode::InvalidInput,
        HostSandboxConfigError::Io(_) => WireErrorCode::IoError,
        HostSandboxConfigError::Internal(_) => WireErrorCode::HostRuntimeFailed,
    };
    ErrorPayload::new(code, error.to_string())
}

fn global_config_to_wire(snapshot: HostSandboxConfigSnapshot) -> HostSandboxGlobalConfigOutput {
    HostSandboxGlobalConfigOutput {
        approval_mode: snapshot.approval_mode,
        mode: snapshot.mode,
        network: snapshot.network,
        escalation: snapshot.escalation,
        writable_roots: snapshot.writable_roots,
        protected_subpaths: snapshot.protected_subpaths,
        denied_read_paths: snapshot.denied_read_paths,
        fail_closed: snapshot.fail_closed,
    }
}

fn policy_to_wire(policy: &SandboxPolicy, has_working_dir: bool) -> HostSandboxPolicyOutput {
    HostSandboxPolicyOutput {
        mode: policy.mode,
        network: policy.network,
        escalation: policy.escalation,
        working_dir: has_working_dir.then(|| policy.working_dir.display().to_string()),
        extra_writable_roots: policy
            .extra_writable_roots
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
        protected_readonly_subpaths: policy
            .protected_readonly_subpaths
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
        denied_read_paths: policy
            .denied_read_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
        fail_closed: policy.fail_closed,
        fingerprint: has_working_dir.then(|| format!("{:016x}", policy.fingerprint())),
    }
}

fn probe_to_wire(probe: &OsSandboxProbe) -> HostSandboxProbeOutput {
    HostSandboxProbeOutput {
        available: probe.available,
        backend: probe.backend.map(|kind| kind.as_str().to_owned()),
        enforces_filesystem_writes: probe.enforces_filesystem_writes,
        enforces_protected_subpaths: probe.enforces_protected_subpaths,
        enforces_denied_reads: probe.enforces_denied_reads,
        enforces_network_isolation: probe.enforces_network_isolation,
        detail: probe.detail.clone(),
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::{
        sandbox::{EscalationPolicy, NetworkPolicy, SandboxMode, SandboxPolicy, SandboxSettings},
        tool::access::{HostResource, ResourceAccess, ResourceLease, ToolPlan},
    };
    #[cfg(windows)]
    use astrcode_extension_sdk::host::{
        HostProcessReadRequest, HostProcessRequest, HostProcessStartRequest,
    };
    use astrcode_extension_sdk::{
        extension::{ExtensionCapability, internal::extension_tasks},
        host::{
            HostNetworkRequest, HostOperation, HostSandboxSetPolicyRequest,
            HostSandboxStatusOutput, HostWorkspaceReadRequest, HostWorkspaceWriteRequest,
            internal::{
                OutboundNetworkError, OutboundNetworkRequest, OutboundNetworkResponse,
                OutboundNetworkService,
            },
        },
        wire::WireErrorCode,
    };
    use serde_json::json;
    use tempfile::tempdir;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::host_router::{HostBackends, HostRouter, InvokeContext};

    struct OkNetworkService;

    #[async_trait::async_trait]
    impl OutboundNetworkService for OkNetworkService {
        async fn request(
            &self,
            request: OutboundNetworkRequest,
            _cancellation: Option<CancellationToken>,
        ) -> Result<OutboundNetworkResponse, OutboundNetworkError> {
            Ok(OutboundNetworkResponse {
                final_url: request.url,
                status: 200,
                headers: Default::default(),
                body: b"ok".to_vec(),
            })
        }
    }

    fn base_context(working_dir: &std::path::Path) -> InvokeContext {
        InvokeContext {
            extension_id: "test.sandbox".into(),
            session_id: Some("session-1".into()),
            working_dir: Some(working_dir.to_string_lossy().into_owned()),
            tasks: Some(extension_tasks("test.sandbox")),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn sandbox_rpc_status_and_set_policy_respect_capability_and_reset() {
        let workspace = tempdir().unwrap();
        let router = HostRouter::from_backends(HostBackends::default());

        // `SandboxStatus` requires no capability and returns default `full_access` + probe.
        let ctx_no_cap = base_context(workspace.path());
        let status: HostSandboxStatusOutput = serde_json::from_value(
            router
                .invoke_operation(HostOperation::SandboxStatus, json!({}), &ctx_no_cap)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(status.policy.mode, SandboxMode::FullAccess);
        assert_eq!(status.policy.network, NetworkPolicy::Disabled);
        assert!(!status.session_override_active);

        // `SandboxSetPolicy` requires `SandboxControl`.
        let denied = router
            .invoke_operation(
                HostOperation::SandboxSetPolicy,
                serde_json::to_value(HostSandboxSetPolicyRequest {
                    mode: Some(SandboxMode::ReadOnly),
                    ..Default::default()
                })
                .unwrap(),
                &ctx_no_cap,
            )
            .await
            .unwrap_err();
        assert_eq!(denied.code_enum(), Some(WireErrorCode::PermissionDenied));

        // With `SandboxControl`, update applies to `SessionSandboxProvider` and resets cleanly.
        let mut ctx_with_cap = base_context(workspace.path());
        ctx_with_cap
            .declared_capabilities
            .push(ExtensionCapability::SandboxControl);
        let updated: HostSandboxStatusOutput = serde_json::from_value(
            router
                .invoke_operation(
                    HostOperation::SandboxSetPolicy,
                    serde_json::to_value(HostSandboxSetPolicyRequest {
                        mode: Some(SandboxMode::ReadOnly),
                        network: Some(NetworkPolicy::Unrestricted),
                        escalation: Some(EscalationPolicy::Never),
                        ..Default::default()
                    })
                    .unwrap(),
                    &ctx_with_cap,
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(updated.policy.mode, SandboxMode::ReadOnly);
        assert_eq!(updated.policy.network, NetworkPolicy::Unrestricted);
        assert_eq!(updated.policy.escalation, EscalationPolicy::Never);
        assert!(updated.session_override_active);
        assert_eq!(
            router
                .sandbox_store()
                .sandbox_override("session-1")
                .unwrap()
                .mode,
            Some(SandboxMode::ReadOnly)
        );

        let reset: HostSandboxStatusOutput = serde_json::from_value(
            router
                .invoke_operation(
                    HostOperation::SandboxSetPolicy,
                    serde_json::to_value(HostSandboxSetPolicyRequest {
                        reset: true,
                        ..Default::default()
                    })
                    .unwrap(),
                    &ctx_with_cap,
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(reset.policy.mode, SandboxMode::FullAccess);
        assert!(!reset.session_override_active);
        assert!(
            router
                .sandbox_store()
                .sandbox_override("session-1")
                .is_none()
        );
    }

    #[tokio::test]
    async fn sandbox_rpc_update_config_enforces_capability_and_uses_port() {
        use std::sync::Mutex as StdMutex;

        use astrcode_core::permission::ApprovalMode;

        struct FakeConfigPort {
            state: StdMutex<HostSandboxConfigSnapshot>,
        }

        #[async_trait::async_trait]
        impl HostSandboxConfigPort for FakeConfigPort {
            async fn snapshot(&self) -> Option<HostSandboxConfigSnapshot> {
                Some(self.state.lock().unwrap().clone())
            }

            async fn update(
                &self,
                patch: HostSandboxConfigUpdate,
            ) -> Result<HostSandboxConfigSnapshot, HostSandboxConfigError> {
                let mut guard = self.state.lock().unwrap();
                if let Some(approval_mode) = patch.approval_mode {
                    guard.approval_mode = approval_mode;
                }
                if let Some(mode) = patch.mode {
                    guard.mode = mode;
                }
                if let Some(network) = patch.network {
                    guard.network = network;
                }
                if let Some(escalation) = patch.escalation {
                    guard.escalation = escalation;
                }
                if let Some(fail_closed) = patch.fail_closed {
                    guard.fail_closed = fail_closed;
                }
                Ok(guard.clone())
            }
        }

        let workspace = tempdir().unwrap();
        let router = HostRouter::from_backends(HostBackends::default());

        // Without capability -> PermissionDenied.
        let ctx_no_cap = base_context(workspace.path());
        let denied = router
            .invoke_operation(
                HostOperation::SandboxUpdateConfig,
                json!({ "mode": "workspace_write" }),
                &ctx_no_cap,
            )
            .await
            .unwrap_err();
        assert_eq!(denied.code_enum(), Some(WireErrorCode::PermissionDenied));

        // With capability but no bound config port -> BackendUnavailable.
        let mut ctx_with_cap = base_context(workspace.path());
        ctx_with_cap
            .declared_capabilities
            .push(ExtensionCapability::SandboxControl);
        let unavailable = router
            .invoke_operation(
                HostOperation::SandboxUpdateConfig,
                json!({ "mode": "workspace_write" }),
                &ctx_with_cap,
            )
            .await
            .unwrap_err();
        assert_eq!(
            unavailable.code_enum(),
            Some(WireErrorCode::BackendUnavailable)
        );

        // Bind port -> update succeeds and status reflects persisted globalConfig.
        router.bind_sandbox_config(Arc::new(FakeConfigPort {
            state: StdMutex::new(HostSandboxConfigSnapshot {
                approval_mode: ApprovalMode::Manual,
                mode: SandboxMode::FullAccess,
                network: NetworkPolicy::Disabled,
                escalation: EscalationPolicy::OnRequest,
                writable_roots: Vec::new(),
                protected_subpaths: vec![".git/hooks".into()],
                denied_read_paths: vec!["~/.ssh".into()],
                fail_closed: true,
            }),
        }));

        let updated: HostSandboxStatusOutput = serde_json::from_value(
            router
                .invoke_operation(
                    HostOperation::SandboxUpdateConfig,
                    json!({
                        "approval_mode": "yolo",
                        "mode": "workspace_write",
                        "network": "unrestricted",
                        "escalation": "never",
                        "fail_closed": false
                    }),
                    &ctx_with_cap,
                )
                .await
                .unwrap(),
        )
        .unwrap();
        let global = updated
            .global_config
            .expect("global_config should be populated when port is bound");
        assert_eq!(global.approval_mode, ApprovalMode::Yolo);
        assert_eq!(global.mode, SandboxMode::WorkspaceWrite);
        assert_eq!(global.network, NetworkPolicy::Unrestricted);
        assert_eq!(global.escalation, EscalationPolicy::Never);
        assert!(!global.fail_closed);

        assert_eq!(
            sandbox_config_error_to_wire(HostSandboxConfigError::Unavailable(
                "shutting down".into()
            ))
            .code_enum(),
            Some(WireErrorCode::BackendUnavailable)
        );
        assert_eq!(
            sandbox_config_error_to_wire(HostSandboxConfigError::Io("disk full".into()))
                .code_enum(),
            Some(WireErrorCode::IoError)
        );
    }

    #[tokio::test]
    async fn workspace_and_network_enforce_sandbox_policy_while_background_calls_pass() {
        let workspace = tempdir().unwrap();
        let secret_dir = tempdir().unwrap();
        let secret_file = secret_dir.path().join("id_rsa");
        std::fs::write(&secret_file, "PRIVATE-KEY").unwrap();
        let hooks_dir = workspace.path().join(".git").join("hooks");
        std::fs::create_dir_all(&hooks_dir).unwrap();

        let router = HostRouter::from_backends(HostBackends {
            outbound_network: Some(Arc::new(OkNetworkService)),
            ..Default::default()
        });
        let settings = SandboxSettings {
            mode: SandboxMode::WorkspaceWrite,
            denied_read_paths: vec![secret_dir.path().to_path_buf()],
            ..SandboxSettings::default()
        };

        // 1. ReadOnly blocks workspace writes with `SandboxDenied`.
        let ro_policy = SandboxPolicy::resolve(
            &SandboxSettings {
                mode: SandboxMode::ReadOnly,
                ..settings.clone()
            },
            workspace.path(),
            None,
        );
        let mut ro_ctx = base_context(workspace.path());
        ro_ctx.declared_capabilities = vec![
            ExtensionCapability::WorkspaceWrite,
            ExtensionCapability::WorkspaceRead,
            ExtensionCapability::WorkspaceSensitivePaths,
            ExtensionCapability::NetworkClient,
        ];
        ro_ctx.resource_lease = Some(ResourceLease::with_sandbox(
            &ToolPlan::new([
                ResourceAccess::write_file(workspace.path().join("notes.txt")),
                ResourceAccess::read_file(&secret_file),
                ResourceAccess::host(HostResource::Network),
            ]),
            ro_policy,
        ));
        let write_err = router
            .invoke_operation(
                HostOperation::WorkspaceWrite,
                serde_json::to_value(HostWorkspaceWriteRequest {
                    path: "notes.txt".into(),
                    content: "blocked".into(),
                    create_dirs: false,
                })
                .unwrap(),
                &ro_ctx,
            )
            .await
            .unwrap_err();
        assert_eq!(write_err.code_enum(), Some(WireErrorCode::SandboxDenied));
        assert!(write_err.message.contains("[SANDBOX_DENIED]"));

        // 2. Denied read path blocks sensitive credential reads even with
        //    `WorkspaceSensitivePaths`.
        let read_err = router
            .invoke_operation(
                HostOperation::WorkspaceRead,
                serde_json::to_value(HostWorkspaceReadRequest {
                    path: secret_file.to_string_lossy().into_owned(),
                    max_bytes: None,
                    line_offset: 0,
                    line_limit: None,
                })
                .unwrap(),
                &ro_ctx,
            )
            .await
            .unwrap_err();
        assert_eq!(read_err.code_enum(), Some(WireErrorCode::SandboxDenied));

        // 3. Network disabled blocks tool calls with `SandboxDenied`, while background extension
        //    calls (`resource_lease = None`) remain allowed.
        let net_err = router
            .invoke_operation(
                HostOperation::NetworkClient,
                serde_json::to_value(HostNetworkRequest::get("https://example.com")).unwrap(),
                &ro_ctx,
            )
            .await
            .unwrap_err();
        assert_eq!(net_err.code_enum(), Some(WireErrorCode::SandboxDenied));

        let mut bg_ctx = base_context(workspace.path());
        bg_ctx.declared_capabilities = vec![ExtensionCapability::NetworkClient];
        let bg_res = router
            .invoke_operation(
                HostOperation::NetworkClient,
                serde_json::to_value(HostNetworkRequest::get("https://example.com")).unwrap(),
                &bg_ctx,
            )
            .await;
        assert!(bg_res.is_ok(), "background call without lease must pass");

        // 4. WorkspaceWrite allows normal files but blocks `.git/hooks/*` even with
        //    `WorkspaceSensitivePaths`.
        let ww_policy = SandboxPolicy::resolve(&settings, workspace.path(), None);
        let mut ww_ctx = base_context(workspace.path());
        ww_ctx.declared_capabilities = vec![
            ExtensionCapability::WorkspaceWrite,
            ExtensionCapability::WorkspaceSensitivePaths,
        ];
        ww_ctx.resource_lease = Some(ResourceLease::with_sandbox(
            &ToolPlan::new([
                ResourceAccess::write_file(workspace.path().join("ok.txt")),
                ResourceAccess::write_file(hooks_dir.join("pre-commit")),
            ]),
            ww_policy,
        ));
        router
            .invoke_operation(
                HostOperation::WorkspaceWrite,
                serde_json::to_value(HostWorkspaceWriteRequest {
                    path: "ok.txt".into(),
                    content: "allowed".into(),
                    create_dirs: false,
                })
                .unwrap(),
                &ww_ctx,
            )
            .await
            .expect("normal workspace file write should succeed");

        let hook_err = router
            .invoke_operation(
                HostOperation::WorkspaceWrite,
                serde_json::to_value(HostWorkspaceWriteRequest {
                    path: ".git/hooks/pre-commit".into(),
                    content: "evil".into(),
                    create_dirs: false,
                })
                .unwrap(),
                &ww_ctx,
            )
            .await
            .unwrap_err();
        assert_eq!(hook_err.code_enum(), Some(WireErrorCode::SandboxDenied));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn host_router_process_enforces_windows_os_sandbox_and_handle_fingerprint() {
        let workspace = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let router = HostRouter::from_backends(HostBackends::default());
        let settings = SandboxSettings {
            mode: SandboxMode::WorkspaceWrite,
            ..SandboxSettings::default()
        };
        let ww_policy = SandboxPolicy::resolve(&settings, workspace.path(), None);

        let mut ctx = base_context(workspace.path());
        ctx.declared_capabilities = vec![ExtensionCapability::ProcessSpawn];
        ctx.resource_lease = Some(ResourceLease::with_sandbox(
            &ToolPlan::host(HostResource::Process),
            ww_policy.clone(),
        ));

        // 1. Confined `ProcessSpawn` cannot write outside workspace.
        let escape_file = outside.path().join("escape-via-router.txt");
        let mut req = HostProcessRequest::new("powershell.exe");
        req.args = vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            format!(
                "Set-Content -Path '{}' -Value 'escaped' -ErrorAction Stop",
                escape_file.display()
            ),
        ];
        let out: astrcode_extension_sdk::host::HostProcessOutput = serde_json::from_value(
            router
                .invoke_operation(
                    HostOperation::ProcessSpawn,
                    serde_json::to_value(req).unwrap(),
                    &ctx,
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!out.success, "sandboxed process must fail outside write");
        assert!(!escape_file.exists());

        // 2. Persistent process handle rejects reuse when sandbox fingerprint changes.
        let mut start_req = HostProcessStartRequest::new("cmd.exe");
        start_req.args = vec!["/C".into(), "echo hello-handle".into()];
        let handle: astrcode_extension_sdk::host::HostProcessHandleOutput = serde_json::from_value(
            router
                .invoke_operation(
                    HostOperation::ProcessStart,
                    serde_json::to_value(start_req).unwrap(),
                    &ctx,
                )
                .await
                .unwrap(),
        )
        .unwrap();

        let ro_policy = SandboxPolicy::resolve(
            &SandboxSettings {
                mode: SandboxMode::ReadOnly,
                ..settings
            },
            workspace.path(),
            None,
        );
        let mut changed_ctx = ctx.clone();
        changed_ctx.resource_lease = Some(ResourceLease::with_sandbox(
            &ToolPlan::host(HostResource::Process),
            ro_policy,
        ));
        let mismatch_err = router
            .invoke_operation(
                HostOperation::ProcessRead,
                serde_json::to_value(HostProcessReadRequest {
                    id: handle.id.clone(),
                    wait_ms: Some(100),
                })
                .unwrap(),
                &changed_ctx,
            )
            .await
            .unwrap_err();
        assert_eq!(mismatch_err.code_enum(), Some(WireErrorCode::SandboxDenied));

        // Kill remains allowed even after sandbox policy change so stale handles can be reaped.
        router
            .invoke_operation(
                HostOperation::ProcessKill,
                serde_json::to_value(astrcode_extension_sdk::host::HostProcessTargetRequest {
                    id: handle.id,
                })
                .unwrap(),
                &changed_ctx,
            )
            .await
            .expect("kill must remain allowed after sandbox policy change");
    }
}
