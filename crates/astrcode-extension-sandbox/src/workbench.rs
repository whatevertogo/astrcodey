//! Interactive pure-SDK Webview workbench and authenticated HTTP routes for `astrcode-sandbox`.

use std::sync::Arc;

use astrcode_extension_sdk::{
    extension::{
        ExtensionCall, ExtensionError, ExtensionHttpHandler, ExtensionHttpResponse, HttpContext,
        WorkbenchAsset, WorkbenchPlacement, WorkbenchView,
    },
    host::{
        HostSandboxSetPolicyRequest, HostSandboxStatusOutput, HostSandboxUpdateGlobalConfigRequest,
    },
    permission::ApprovalMode,
    sandbox::{EscalationPolicy, NetworkPolicy, SandboxMode},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::driver::{ContainerPool, ContainerPoolSnapshot};

pub(crate) const SANDBOX_WORKBENCH_VIEW_ID: &str = "sandbox";
pub(crate) const SANDBOX_WORKBENCH_VIEW_TITLE: &str = "沙箱与权限";
pub(crate) const SANDBOX_STATUS_ROUTE: &str = "/status";
pub(crate) const SANDBOX_GLOBAL_CONFIG_ROUTE: &str = "/global-config";
pub(crate) const SANDBOX_SESSION_POLICY_ROUTE: &str = "/session-policy";
pub(crate) const SANDBOX_HEALTH_ROUTE: &str = "/health";
pub(crate) const SANDBOX_CONTAINERS_DESTROY_ROUTE: &str = "/containers/destroy";

const UI_INDEX_HTML: &str = include_str!("../ui/index.html");
const UI_APP_JS: &str = include_str!("../ui/app.js");

pub(crate) fn workbench_view() -> WorkbenchView {
    WorkbenchView::webview(
        SANDBOX_WORKBENCH_VIEW_ID,
        SANDBOX_WORKBENCH_VIEW_TITLE,
        "/index.html",
    )
    .icon("shield")
    .order(35)
    .placement(WorkbenchPlacement::PrimaryNav)
}

pub(crate) fn workbench_assets() -> [WorkbenchAsset; 2] {
    [
        WorkbenchAsset::html("/index.html", UI_INDEX_HTML),
        WorkbenchAsset::js("/app.js", UI_APP_JS),
    ]
}

fn host_status_to_http_json(status: &HostSandboxStatusOutput) -> Value {
    let global_config = status.global_config.as_ref().map(|g| {
        json!({
            "approvalMode": g.approval_mode,
            "mode": g.mode,
            "network": g.network,
            "escalation": g.escalation,
            "writableRoots": g.writable_roots,
            "protectedSubpaths": g.protected_subpaths,
            "deniedReadPaths": g.denied_read_paths,
            "failClosed": g.fail_closed,
        })
    });
    json!({
        "policy": {
            "mode": status.policy.mode,
            "network": status.policy.network,
            "escalation": status.policy.escalation,
            "workingDir": status.policy.working_dir,
            "extraWritableRoots": status.policy.extra_writable_roots,
            "protectedReadonlySubpaths": status.policy.protected_readonly_subpaths,
            "deniedReadPaths": status.policy.denied_read_paths,
            "failClosed": status.policy.fail_closed,
            "fingerprint": status.policy.fingerprint,
        },
        "probe": {
            "available": status.probe.available,
            "backend": status.probe.backend,
            "enforcesFilesystemWrites": status.probe.enforces_filesystem_writes,
            "enforcesProtectedSubpaths": status.probe.enforces_protected_subpaths,
            "enforcesDeniedReads": status.probe.enforces_denied_reads,
            "enforcesNetworkIsolation": status.probe.enforces_network_isolation,
            "detail": status.probe.detail,
        },
        "sessionOverrideActive": status.session_override_active,
        "globalConfig": global_config,
    })
}

pub(crate) fn build_status_payload(
    host_status: Option<&HostSandboxStatusOutput>,
    pool: &ContainerPoolSnapshot,
) -> Value {
    json!({
        "hostStatus": host_status.map(host_status_to_http_json),
        "containerPool": pool,
    })
}

pub(crate) struct SandboxStatusHttpHandler {
    pub pool: Arc<ContainerPool>,
}

#[async_trait::async_trait]
impl ExtensionHttpHandler for SandboxStatusHttpHandler {
    async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        let host_status = match ctx.host().sandbox() {
            Ok(client) => client.status().await.ok(),
            Err(_) => None,
        };
        let snapshot = self.pool.snapshot();
        Ok(ExtensionHttpResponse::json(
            200,
            build_status_payload(host_status.as_ref(), &snapshot),
        ))
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct UpdateGlobalConfigHttpRequest {
    approval_mode: Option<ApprovalMode>,
    mode: Option<SandboxMode>,
    network: Option<NetworkPolicy>,
    escalation: Option<EscalationPolicy>,
    writable_roots: Option<Vec<String>>,
    protected_subpaths: Option<Vec<String>>,
    denied_read_paths: Option<Vec<String>>,
    fail_closed: Option<bool>,
}

pub(crate) struct SandboxGlobalConfigHttpHandler {
    pub pool: Arc<ContainerPool>,
}

#[async_trait::async_trait]
impl ExtensionHttpHandler for SandboxGlobalConfigHttpHandler {
    async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        let req: UpdateGlobalConfigHttpRequest = ctx.json()?;
        let wire_req = HostSandboxUpdateGlobalConfigRequest {
            approval_mode: req.approval_mode,
            mode: req.mode,
            network: req.network,
            escalation: req.escalation,
            writable_roots: req.writable_roots,
            protected_subpaths: req.protected_subpaths,
            denied_read_paths: req.denied_read_paths,
            fail_closed: req.fail_closed,
        };
        let updated = ctx.host().sandbox()?.update_config(wire_req).await?;
        let snapshot = self.pool.snapshot();
        Ok(ExtensionHttpResponse::json(
            200,
            build_status_payload(Some(&updated), &snapshot),
        ))
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct SetSessionPolicyHttpRequest {
    mode: Option<SandboxMode>,
    network: Option<NetworkPolicy>,
    escalation: Option<EscalationPolicy>,
    extra_writable_roots: Vec<String>,
    reset: bool,
}

pub(crate) struct SandboxSessionPolicyHttpHandler {
    pub pool: Arc<ContainerPool>,
}

#[async_trait::async_trait]
impl ExtensionHttpHandler for SandboxSessionPolicyHttpHandler {
    async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        let req: SetSessionPolicyHttpRequest = ctx.json()?;
        let wire_req = HostSandboxSetPolicyRequest {
            mode: req.mode,
            network: req.network,
            escalation: req.escalation,
            extra_writable_roots: req.extra_writable_roots,
            reset: req.reset,
        };
        let updated = ctx.host().sandbox()?.set_policy(wire_req).await?;
        let snapshot = self.pool.snapshot();
        Ok(ExtensionHttpResponse::json(
            200,
            build_status_payload(Some(&updated), &snapshot),
        ))
    }
}

pub(crate) struct SandboxHealthHttpHandler {
    pub pool: Arc<ContainerPool>,
}

#[async_trait::async_trait]
impl ExtensionHttpHandler for SandboxHealthHttpHandler {
    async fn handle(&self, _ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        let health = self.pool.health().await;
        Ok(ExtensionHttpResponse::json(200, json!(health)))
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct DestroyContainersRequest {
    session_id: Option<String>,
    all: bool,
}

pub(crate) struct SandboxContainersDestroyHttpHandler {
    pub pool: Arc<ContainerPool>,
}

#[async_trait::async_trait]
impl ExtensionHttpHandler for SandboxContainersDestroyHttpHandler {
    async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        let request: DestroyContainersRequest = ctx.json()?;
        let destroyed = if request.all {
            let before = self.pool.snapshot().active_count;
            self.pool.destroy_all().await;
            before
        } else if let Some(session_id) = request
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            let removed = self
                .pool
                .destroy_session(session_id)
                .await
                .map_err(|error| ExtensionError::Internal(error.to_string()))?;
            usize::from(removed)
        } else {
            return Err(ExtensionError::invalid_input(
                "provide either `all: true` or a non-empty `sessionId`",
                "pass `{ \"all\": true }` or `{ \"sessionId\": \"...\" }`".to_owned(),
            ));
        };
        Ok(ExtensionHttpResponse::json(
            200,
            json!({
                "destroyed": destroyed,
                "containerPool": self.pool.snapshot(),
            }),
        ))
    }
}
