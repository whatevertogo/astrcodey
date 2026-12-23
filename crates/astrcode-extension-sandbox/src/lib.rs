#![forbid(unsafe_code)]

//! astrcode-extension-sandbox — Built-in pure-SDK container sandbox extension (`default_enabled =
//! false`).
//!
//! Provides:
//! - Strict-schema container tools (`sandbox_exec`, `sandbox_python`, `sandbox_files`) backed by
//!   fixed internal Docker CLI and Shipyard HTTP API drivers (dual-world Option A).
//! - Reusable versioned services (`sandbox.*@1`) for downstream Rust and Python extensions.
//! - `/sandbox` slash command for inspecting/updating session OS sandbox policies and containers.
//! - Workbench Dock `Sandbox` status view (`GET /status`).
//! - Automatic session container cleanup on `SessionShutdown`, `SessionDeleted`, and extension
//!   `stop()`.

mod command;
mod config;
mod driver;
mod services;
mod tools;
mod workbench;

use std::{sync::Arc, time::Duration};

use astrcode_extension_sdk::{
    builder::manifest,
    extension::{
        Extension, ExtensionCapability, ExtensionConfig, ExtensionConfigUpdate, ExtensionError,
        ExtensionHttpMethod, ExtensionHttpRoute, ExtensionManifest, ExtensionStartContext,
        ExtensionStopContext, HookMode, HookResult, LifecycleContext, LifecycleEvent,
        LifecycleHandler, Registrar, ToolHandler,
    },
};
use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use tokio::sync::watch;

use crate::{config::SandboxExtensionConfig, driver::ContainerPool};

const TTL_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Returns the built-in sandbox extension instance.
pub fn extension() -> Arc<dyn Extension> {
    let config = Arc::new(RwLock::new(SandboxExtensionConfig::default()));
    let pool = Arc::new(ContainerPool::new(Arc::clone(&config)));
    Arc::new(SandboxExtension {
        config,
        pool,
        sweeper_stop: Mutex::new(None),
    })
}

/// Validates a candidate `[extensions.astrcode-sandbox]` configuration without instantiating
/// runtime state.
pub fn validate_config(config: &ExtensionConfig) -> Result<(), ExtensionError> {
    SandboxExtensionConfig::from_extension_config(config).map(|_| ())
}

struct SandboxExtension {
    config: Arc<RwLock<SandboxExtensionConfig>>,
    pool: Arc<ContainerPool>,
    sweeper_stop: Mutex<Option<watch::Sender<bool>>>,
}

#[async_trait::async_trait]
impl Extension for SandboxExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest(config::EXTENSION_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .description(env!("CARGO_PKG_DESCRIPTION"))
            .capability(ExtensionCapability::SandboxControl)
            .capability(ExtensionCapability::AuthenticatedHttp)
            .build()
    }

    fn validate_config(&self, config: &ExtensionConfig) -> Result<(), ExtensionError> {
        validate_config(config)
    }

    async fn config_view(&self, raw: &Value, enabled: bool) -> Option<Value> {
        Some(config::config_view(raw, enabled))
    }

    async fn apply_config_update(
        &self,
        current: &mut Value,
        patch: &Value,
        currently_enabled: bool,
    ) -> Option<Result<ExtensionConfigUpdate, ExtensionError>> {
        Some(config::apply_config_update(
            current,
            patch,
            currently_enabled,
        ))
    }

    async fn start(&self, ctx: ExtensionStartContext) -> Result<(), ExtensionError> {
        let parsed = SandboxExtensionConfig::from_extension_config(ctx.config())?;
        *self.config.write() = parsed;
        let _ = self.pool.evict_expired().await;

        let (stop_tx, stop_rx) = watch::channel(false);
        if let Some(prev) = self.sweeper_stop.lock().replace(stop_tx) {
            let _ = prev.send(true);
        }
        let pool = Arc::clone(&self.pool);
        let shutdown = ctx.tasks().cancellation();
        ctx.tasks().spawn("sandbox-ttl-sweeper", async move {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    tracing::debug!("sandbox TTL sweeper cancelled by extension shutdown");
                }
                _ = pool.run_ttl_sweeper(TTL_SWEEP_INTERVAL, stop_rx) => {}
            }
        });
        Ok(())
    }

    async fn stop(&self, _ctx: ExtensionStopContext) -> Result<(), ExtensionError> {
        if let Some(stop_tx) = self.sweeper_stop.lock().take() {
            let _ = stop_tx.send(true);
        }
        self.pool.destroy_all().await;
        Ok(())
    }

    fn register(&self, reg: &mut Registrar) {
        let tool_handler: Arc<dyn ToolHandler> = Arc::new(tools::SandboxToolHandler {
            pool: Arc::clone(&self.pool),
        });
        reg.tool(tools::sandbox_exec_definition(), Arc::clone(&tool_handler));
        reg.tool(
            tools::sandbox_python_definition(),
            Arc::clone(&tool_handler),
        );
        reg.tool(tools::sandbox_files_definition(), tool_handler);

        for key in services::ALL_SERVICE_KEYS {
            reg.service(
                *key,
                Arc::new(services::SandboxServiceHandler {
                    key,
                    pool: Arc::clone(&self.pool),
                }),
            );
        }

        reg.command(
            command::slash_command_definition(),
            Arc::new(command::SandboxCommandHandler {
                pool: Arc::clone(&self.pool),
            }),
        );

        let cleanup: Arc<dyn LifecycleHandler> = Arc::new(SandboxSessionCleanupHandler {
            pool: Arc::clone(&self.pool),
        });
        reg.on_lifecycle(
            LifecycleEvent::SessionShutdown,
            HookMode::NonBlocking,
            0,
            Arc::clone(&cleanup),
        );
        reg.on_lifecycle(
            LifecycleEvent::SessionDeleted,
            HookMode::NonBlocking,
            0,
            cleanup,
        );

        reg.workbench_view(workbench::workbench_view());
        for asset in workbench::workbench_assets() {
            reg.workbench_asset(asset);
        }
        reg.http_route(
            ExtensionHttpRoute::authenticated(
                ExtensionHttpMethod::Get,
                workbench::SANDBOX_STATUS_ROUTE,
            )
            .description("Inspect host OS sandbox policy, global config, and active containers"),
            Arc::new(workbench::SandboxStatusHttpHandler {
                pool: Arc::clone(&self.pool),
            }),
        );
        reg.http_route(
            ExtensionHttpRoute::authenticated(
                ExtensionHttpMethod::Post,
                workbench::SANDBOX_GLOBAL_CONFIG_ROUTE,
            )
            .description("Persist global host [sandbox] and runtime.approvalMode settings"),
            Arc::new(workbench::SandboxGlobalConfigHttpHandler {
                pool: Arc::clone(&self.pool),
            }),
        );
        reg.http_route(
            ExtensionHttpRoute::authenticated(
                ExtensionHttpMethod::Post,
                workbench::SANDBOX_SESSION_POLICY_ROUTE,
            )
            .description("Apply or reset an in-memory sandbox override for the active session"),
            Arc::new(workbench::SandboxSessionPolicyHttpHandler {
                pool: Arc::clone(&self.pool),
            }),
        );
        reg.http_route(
            ExtensionHttpRoute::authenticated(
                ExtensionHttpMethod::Get,
                workbench::SANDBOX_HEALTH_ROUTE,
            )
            .description("Probe configured container sandbox backend health"),
            Arc::new(workbench::SandboxHealthHttpHandler {
                pool: Arc::clone(&self.pool),
            }),
        );
        reg.http_route(
            ExtensionHttpRoute::authenticated(
                ExtensionHttpMethod::Post,
                workbench::SANDBOX_CONTAINERS_DESTROY_ROUTE,
            )
            .description("Destroy one session container or all active session containers"),
            Arc::new(workbench::SandboxContainersDestroyHttpHandler {
                pool: Arc::clone(&self.pool),
            }),
        );
    }
}

struct SandboxSessionCleanupHandler {
    pool: Arc<ContainerPool>,
}

#[async_trait::async_trait]
impl LifecycleHandler for SandboxSessionCleanupHandler {
    async fn handle(&self, ctx: LifecycleContext) -> Result<HookResult, ExtensionError> {
        let session_id = ctx.session_id().to_string();
        if let Err(error) = self.pool.destroy_session(&session_id).await {
            tracing::warn!(
                session_id = %session_id,
                %error,
                "failed to clean up sandbox container on session lifecycle event"
            );
        }
        let _ = self.pool.evict_expired().await;
        Ok(HookResult::Allow)
    }
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::extension::Registrar;

    use super::*;

    #[test]
    fn sandbox_extension_registers_strict_tools_services_command_and_workbench() {
        let ext = extension();
        let manifest = ext.manifest();
        assert_eq!(manifest.id(), "astrcode-sandbox");

        let mut registrar = Registrar::new();
        ext.register(&mut registrar);
        let (_, registrations) = registrar
            .finish(manifest)
            .expect("sandbox extension registrations must match manifest");

        assert_eq!(registrations.tools().len(), 3);
        for tool in registrations.tools() {
            assert!(
                tool.definition().strict,
                "tool `{}` must opt into strict mode",
                tool.definition().name
            );
        }

        let service_keys: Vec<String> = registrations
            .services()
            .iter()
            .map(|s| s.key().to_string())
            .collect();
        for expected in services::ALL_SERVICE_KEYS {
            assert!(
                service_keys.iter().any(|k| k == expected),
                "missing service {expected}"
            );
        }

        assert_eq!(registrations.commands().len(), 1);
        assert_eq!(registrations.commands()[0].0.name, "sandbox");
        assert_eq!(registrations.workbench_views().len(), 1);
        assert_eq!(registrations.workbench_views()[0].id, "sandbox");
        assert_eq!(registrations.workbench_assets().len(), 2);
        assert_eq!(registrations.http_routes().len(), 5);
    }

    #[test]
    fn workbench_status_payload_handles_unbound_and_populated_states() {
        let empty_pool = driver::ContainerPoolSnapshot {
            backend: config::SandboxBackendKind::None,
            active_count: 0,
            containers: Vec::new(),
        };
        let unbound = workbench::build_status_payload(None, &empty_pool);
        assert!(unbound["hostStatus"].is_null());
        assert_eq!(unbound["containerPool"]["backend"], "none");

        let host_status = astrcode_extension_sdk::host::HostSandboxStatusOutput {
            policy: astrcode_extension_sdk::host::HostSandboxPolicyOutput {
                mode: astrcode_extension_sdk::sandbox::SandboxMode::WorkspaceWrite,
                network: astrcode_extension_sdk::sandbox::NetworkPolicy::Disabled,
                escalation: astrcode_extension_sdk::sandbox::EscalationPolicy::OnRequest,
                working_dir: Some("/repo".into()),
                extra_writable_roots: Vec::new(),
                protected_readonly_subpaths: Vec::new(),
                denied_read_paths: Vec::new(),
                fail_closed: true,
                fingerprint: Some("0123456789abcdef".into()),
            },
            probe: astrcode_extension_sdk::host::HostSandboxProbeOutput {
                available: true,
                backend: Some("windows_restricted_token".into()),
                enforces_filesystem_writes: true,
                enforces_protected_subpaths: true,
                enforces_denied_reads: false,
                enforces_network_isolation: false,
                detail: "ok".into(),
            },
            session_override_active: true,
            global_config: Some(
                astrcode_extension_sdk::host::HostSandboxGlobalConfigOutput {
                    approval_mode: astrcode_extension_sdk::permission::ApprovalMode::Manual,
                    mode: astrcode_extension_sdk::sandbox::SandboxMode::WorkspaceWrite,
                    network: astrcode_extension_sdk::sandbox::NetworkPolicy::Disabled,
                    escalation: astrcode_extension_sdk::sandbox::EscalationPolicy::OnRequest,
                    writable_roots: Vec::new(),
                    protected_subpaths: vec![".git/hooks".into()],
                    denied_read_paths: vec!["~/.ssh".into()],
                    fail_closed: true,
                },
            ),
        };
        let populated = workbench::build_status_payload(Some(&host_status), &empty_pool);
        assert_eq!(
            populated["hostStatus"]["probe"]["backend"],
            "windows_restricted_token"
        );
        assert_eq!(populated["hostStatus"]["policy"]["mode"], "workspace_write");
        assert_eq!(populated["hostStatus"]["sessionOverrideActive"], true);
        assert_eq!(
            populated["hostStatus"]["globalConfig"]["approvalMode"],
            "manual"
        );
    }
}
