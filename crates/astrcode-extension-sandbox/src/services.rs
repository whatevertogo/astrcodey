//! Versioned ecosystem services (`sandbox.*@1`) exposing host OS sandbox status/binding and
//! session container lifecycle to downstream Rust and Python extensions.

use std::sync::Arc;

use astrcode_extension_sdk::{
    extension::{ExtensionCall, ServiceContext, ServiceHandler},
    host::{HostError, HostSandboxSetPolicyRequest},
    sandbox::{EscalationPolicy, NetworkPolicy, SandboxMode},
    wire::WireErrorCode,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::driver::{ContainerError, ContainerExecRequest, ContainerPool};

pub(crate) const SVC_STATUS: &str = "sandbox.status@1";
pub(crate) const SVC_SESSION_BIND: &str = "sandbox.session.bind@1";
pub(crate) const SVC_CONTAINER_ENSURE: &str = "sandbox.container.ensure@1";
pub(crate) const SVC_CONTAINER_EXEC: &str = "sandbox.container.exec@1";
pub(crate) const SVC_CONTAINER_FILES: &str = "sandbox.container.files@1";
pub(crate) const SVC_CONTAINER_DESTROY: &str = "sandbox.container.destroy@1";

pub(crate) const ALL_SERVICE_KEYS: &[&str] = &[
    SVC_STATUS,
    SVC_SESSION_BIND,
    SVC_CONTAINER_ENSURE,
    SVC_CONTAINER_EXEC,
    SVC_CONTAINER_FILES,
    SVC_CONTAINER_DESTROY,
];

pub(crate) struct SandboxServiceHandler {
    pub key: &'static str,
    pub pool: Arc<ContainerPool>,
}

#[async_trait::async_trait]
impl ServiceHandler for SandboxServiceHandler {
    async fn invoke(&self, ctx: ServiceContext, input: Value) -> Result<Value, HostError> {
        match self.key {
            SVC_STATUS => self.handle_status(&ctx).await,
            SVC_SESSION_BIND => self.handle_session_bind(&ctx, input).await,
            SVC_CONTAINER_ENSURE => self.handle_container_ensure(&ctx, input).await,
            SVC_CONTAINER_EXEC => self.handle_container_exec(&ctx, input).await,
            SVC_CONTAINER_FILES => self.handle_container_files(&ctx, input).await,
            SVC_CONTAINER_DESTROY => self.handle_container_destroy(&ctx, input).await,
            other => Err(HostError::new(
                WireErrorCode::DispatchFailed,
                format!("unhandled sandbox service key `{other}`"),
            )),
        }
    }
}

impl SandboxServiceHandler {
    async fn handle_status(&self, ctx: &ServiceContext) -> Result<Value, HostError> {
        let host_status = match ctx.host().sandbox() {
            Ok(client) => client.status().await.ok(),
            Err(_) => None,
        };
        let pool_snapshot = self.pool.snapshot();
        to_service_json(json!({
            "hostSandbox": host_status,
            "containers": pool_snapshot,
        }))
    }

    async fn handle_session_bind(
        &self,
        ctx: &ServiceContext,
        input: Value,
    ) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct BindReq {
            #[serde(default)]
            mode: Option<SandboxMode>,
            #[serde(default)]
            network: Option<NetworkPolicy>,
            #[serde(default)]
            escalation: Option<EscalationPolicy>,
            #[serde(default)]
            extra_writable_roots: Vec<String>,
            #[serde(default)]
            reset: bool,
        }
        let req: BindReq = parse_input(input)?;
        let status = ctx
            .host()
            .sandbox()?
            .set_policy(HostSandboxSetPolicyRequest {
                mode: req.mode,
                network: req.network,
                escalation: req.escalation,
                extra_writable_roots: req.extra_writable_roots,
                reset: req.reset,
            })
            .await?;
        to_service_json(status)
    }

    async fn handle_container_ensure(
        &self,
        ctx: &ServiceContext,
        input: Value,
    ) -> Result<Value, HostError> {
        #[derive(Default, Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct EnsureReq {
            #[serde(default)]
            session_id: Option<String>,
        }
        let req: EnsureReq = if input.is_null() {
            EnsureReq::default()
        } else {
            parse_input(input)?
        };
        let session_id = resolve_session_id(ctx, req.session_id.as_deref())?;
        let handle = self
            .pool
            .ensure_session(&session_id, ctx.working_dir())
            .await
            .map_err(map_container_error)?;
        to_service_json(handle)
    }

    async fn handle_container_exec(
        &self,
        ctx: &ServiceContext,
        input: Value,
    ) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct ExecReq {
            #[serde(default)]
            session_id: Option<String>,
            command: String,
            #[serde(default)]
            cwd: Option<String>,
            #[serde(default)]
            timeout_secs: Option<u64>,
            #[serde(default)]
            stdin: Option<String>,
        }
        let req: ExecReq = parse_input(input)?;
        let session_id = resolve_session_id(ctx, req.session_id.as_deref())?;
        let (handle, output) = self
            .pool
            .exec(
                &session_id,
                ctx.working_dir(),
                ContainerExecRequest {
                    command: req.command,
                    cwd: req.cwd,
                    timeout_secs: req.timeout_secs,
                    stdin: req.stdin,
                },
            )
            .await
            .map_err(map_container_error)?;
        to_service_json(json!({
            "container": handle,
            "output": output,
        }))
    }

    async fn handle_container_files(
        &self,
        ctx: &ServiceContext,
        input: Value,
    ) -> Result<Value, HostError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum FileOp {
            Read,
            Write,
            List,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct FilesReq {
            #[serde(default)]
            session_id: Option<String>,
            action: FileOp,
            path: String,
            #[serde(default)]
            content: Option<String>,
        }
        let req: FilesReq = parse_input(input)?;
        let session_id = resolve_session_id(ctx, req.session_id.as_deref())?;
        match req.action {
            FileOp::Read => {
                let (handle, path, content) = self
                    .pool
                    .read_file(&session_id, ctx.working_dir(), &req.path)
                    .await
                    .map_err(map_container_error)?;
                to_service_json(json!({
                    "container": handle,
                    "path": path,
                    "content": content,
                }))
            },
            FileOp::Write => {
                let content = req.content.ok_or_else(|| {
                    HostError::new(
                        WireErrorCode::InvalidInput,
                        "`content` is required when `action` is `write`",
                    )
                })?;
                let (handle, path, bytes_written) = self
                    .pool
                    .write_file(&session_id, ctx.working_dir(), &req.path, &content)
                    .await
                    .map_err(map_container_error)?;
                to_service_json(json!({
                    "container": handle,
                    "path": path,
                    "bytesWritten": bytes_written,
                }))
            },
            FileOp::List => {
                let (handle, path, entries) = self
                    .pool
                    .list_files(&session_id, ctx.working_dir(), &req.path)
                    .await
                    .map_err(map_container_error)?;
                to_service_json(json!({
                    "container": handle,
                    "path": path,
                    "entries": entries,
                }))
            },
        }
    }

    async fn handle_container_destroy(
        &self,
        ctx: &ServiceContext,
        input: Value,
    ) -> Result<Value, HostError> {
        #[derive(Default, Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct DestroyReq {
            #[serde(default)]
            session_id: Option<String>,
        }
        let req: DestroyReq = if input.is_null() {
            DestroyReq::default()
        } else {
            parse_input(input)?
        };
        let session_id = resolve_session_id(ctx, req.session_id.as_deref())?;
        let destroyed = self
            .pool
            .destroy_session(&session_id)
            .await
            .map_err(map_container_error)?;
        to_service_json(json!({
            "sessionId": session_id,
            "destroyed": destroyed,
        }))
    }
}

fn resolve_session_id(ctx: &ServiceContext, explicit: Option<&str>) -> Result<String, HostError> {
    let active = ctx
        .session_id()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            HostError::new(
                WireErrorCode::ContextUnavailable,
                "active session context is required for sandbox container operations",
            )
        })?;
    if let Some(target) = explicit.map(str::trim).filter(|s| !s.is_empty())
        && target != active
    {
        return Err(HostError::new(
            WireErrorCode::PermissionDenied,
            format!(
                "extension `{}` cannot target session `{target}` container from session `{active}`",
                ctx.caller_extension_id()
            ),
        ));
    }
    Ok(active.to_owned())
}

fn parse_input<T: for<'de> Deserialize<'de>>(input: Value) -> Result<T, HostError> {
    serde_json::from_value(input)
        .map_err(|error| HostError::new(WireErrorCode::InvalidInput, error.to_string()))
}

fn to_service_json(value: impl Serialize) -> Result<Value, HostError> {
    serde_json::to_value(value)
        .map_err(|error| HostError::new(WireErrorCode::DispatchFailed, error.to_string()))
}

fn map_container_error(error: ContainerError) -> HostError {
    match error {
        ContainerError::InvalidInput(msg) => HostError::new(WireErrorCode::InvalidInput, msg),
        ContainerError::BackendNotConfigured => {
            HostError::new(WireErrorCode::BackendUnavailable, error.to_string())
        },
        ContainerError::Timeout(_) => HostError::new(WireErrorCode::Timeout, error.to_string()),
        ContainerError::CommandFailed(_) | ContainerError::Http(_) => {
            HostError::new(WireErrorCode::DispatchFailed, error.to_string())
        },
    }
}
