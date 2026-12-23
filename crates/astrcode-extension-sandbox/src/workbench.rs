//! Authenticated HTTP `/status` render-spec route backing the Workbench `Sandbox` Dock tab.

use std::sync::Arc;

use astrcode_extension_sdk::{
    extension::{
        ExtensionCall, ExtensionError, ExtensionHttpHandler, ExtensionHttpResponse, HttpContext,
        WorkbenchPlacement, WorkbenchView,
    },
    host::HostSandboxStatusOutput,
};
use parking_lot::RwLock;
use serde_json::{Value, json};

use crate::{
    config::{SandboxBackendKind, SandboxExtensionConfig},
    driver::{ContainerPool, ContainerPoolSnapshot},
};

pub(crate) const SANDBOX_WORKBENCH_VIEW_ID: &str = "sandbox";
pub(crate) const SANDBOX_WORKBENCH_VIEW_TITLE: &str = "Sandbox";
pub(crate) const SANDBOX_STATUS_ROUTE: &str = "/status";

pub(crate) fn workbench_view() -> WorkbenchView {
    WorkbenchView::render_spec(
        SANDBOX_WORKBENCH_VIEW_ID,
        SANDBOX_WORKBENCH_VIEW_TITLE,
        SANDBOX_STATUS_ROUTE,
    )
    .icon("shield")
    .order(35)
    .placement(WorkbenchPlacement::DockTab)
}

pub(crate) struct SandboxStatusHttpHandler {
    pub config: Arc<RwLock<SandboxExtensionConfig>>,
    pub pool: Arc<ContainerPool>,
}

#[async_trait::async_trait]
impl ExtensionHttpHandler for SandboxStatusHttpHandler {
    async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        let host_status = match ctx.host().sandbox() {
            Ok(client) => client.status().await.ok(),
            Err(_) => None,
        };
        let cfg = self.config.read().clone();
        let snapshot = self.pool.snapshot();
        Ok(ExtensionHttpResponse::json(
            200,
            build_status_render_spec(host_status.as_ref(), &cfg, &snapshot),
        ))
    }
}

pub(crate) fn build_status_render_spec(
    host_status: Option<&HostSandboxStatusOutput>,
    cfg: &SandboxExtensionConfig,
    pool: &ContainerPoolSnapshot,
) -> Value {
    let mut children = Vec::new();

    if let Some(status) = host_status {
        let mode_tone = match status.policy.mode {
            astrcode_extension_sdk::sandbox::SandboxMode::ReadOnly => "accent",
            astrcode_extension_sdk::sandbox::SandboxMode::WorkspaceWrite => "success",
            astrcode_extension_sdk::sandbox::SandboxMode::FullAccess => "warning",
        };
        let host_entries = vec![
            json!({
                "key": "OS 沙箱后端",
                "value": status.probe.backend.as_deref().unwrap_or("none"),
                "tone": if status.probe.available { "success" } else { "warning" }
            }),
            json!({
                "key": "当前模式",
                "value": status.policy.mode.as_str(),
                "tone": mode_tone
            }),
            json!({
                "key": "网络策略",
                "value": status.policy.network.as_str(),
                "tone": if matches!(status.policy.network, astrcode_extension_sdk::sandbox::NetworkPolicy::Disabled) {
                    "success"
                } else {
                    "warning"
                }
            }),
            json!({
                "key": "提权策略",
                "value": status.policy.escalation.as_str(),
                "tone": "accent"
            }),
            json!({
                "key": "会话覆写",
                "value": if status.session_override_active { "已启用" } else { "继承全局配置" },
                "tone": if status.session_override_active { "accent" } else { "muted" }
            }),
        ];
        children.push(json!({
            "type": "key_value",
            "entries": host_entries
        }));
    } else {
        children.push(json!({
            "type": "text",
            "tone": "muted",
            "text": "当前未绑定活动会话，无法查询会话级宿主机沙箱状态。"
        }));
    }

    let backend_detail = match cfg.backend {
        SandboxBackendKind::None => "未启用（仅宿主机 OS 沙箱）".to_owned(),
        SandboxBackendKind::Docker => format!(
            "docker ({}, image={}, network={})",
            cfg.docker.binary,
            cfg.docker.image,
            if cfg.docker.network_disabled {
                "disabled"
            } else {
                "enabled"
            }
        ),
        SandboxBackendKind::Shipyard => format!(
            "shipyard ({}, profile={})",
            cfg.shipyard.base_url.as_deref().unwrap_or("<unset>"),
            cfg.shipyard.bay_profile
        ),
    };

    children.push(json!({
        "type": "key_value",
        "entries": [
            {
                "key": "容器后端",
                "value": backend_detail,
                "tone": if cfg.backend == SandboxBackendKind::None { "muted" } else { "accent" }
            },
            {
                "key": "活跃容器数",
                "value": pool.active_count.to_string(),
                "tone": if pool.active_count > 0 { "success" } else { "muted" }
            }
        ]
    }));

    let mut markdown = String::from(
        "### 快速命令\n\n- `/sandbox status` 查看宿主机 OS 沙箱与容器状态\n- `/sandbox mode \
         read_only | workspace_write | full_access`\n- `/sandbox network disabled | \
         unrestricted`\n- `/sandbox escalation never | on_failure | on_request`\n- `/sandbox \
         reset` 恢复全局默认沙箱策略\n- `/sandbox container status | destroy` 管理会话容器",
    );
    if !pool.containers.is_empty() {
        markdown.push_str("\n\n### 活跃会话容器\n");
        for item in &pool.containers {
            markdown.push_str(&format!(
                "\n- `{}` -> `{}` (`{}`, idle {}s/{}s)",
                item.session_id,
                item.container_id,
                item.backend.as_str(),
                item.idle_secs,
                item.ttl_secs
            ));
        }
    }
    children.push(json!({
        "type": "markdown",
        "text": markdown
    }));

    json!({
        "type": "box",
        "title": SANDBOX_WORKBENCH_VIEW_TITLE,
        "children": children
    })
}
