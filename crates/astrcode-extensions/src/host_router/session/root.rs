use std::{future::Future, sync::Arc};

use astrcode_core::tool::{
    CreateRootSessionRequest as CoreCreateRootSessionRequest, ForkSessionRequest,
    SessionAccessPair, SessionApiError, SessionOperations, SubmitTurnRequest,
};
use astrcode_extension_sdk::{
    host::{
        Acknowledgement, HostConfigureSessionModelOutput, HostConfigureSessionModelRequest,
        HostOperation,
    },
    wire::{
        ErrorPayload, WireErrorCode,
        session::{
            HostCreateRootSessionRequest, HostCreateSessionOutput, HostForkRootSessionRequest,
            HostRootSubmitTurnRequest, HostSessionStateOutput, HostSessionTargetRequest,
            HostSubmitTurnOutput,
        },
    },
};
use astrcode_storage::SessionReader;

use super::{
    SessionGroup, configure_model_output, create_session_output, map_configure_model_target,
    map_tool_selection, reject_wait_for_result_on_peer_thread, required_session_ops,
    required_session_ops_arc, session_state_output, storage_call, submit_turn_output,
};
use crate::host_router::{InvokeContext, acknowledgement, run_blocking_io, wire_payload};

impl SessionGroup {
    async fn owned_root_call<T, Output, Fut>(
        &self,
        operation: HostOperation,
        target_session_id: &str,
        ctx: &InvokeContext,
        call: impl FnOnce(Arc<dyn SessionOperations>, SessionAccessPair) -> Fut,
        map_output: impl FnOnce(T) -> Output,
    ) -> Result<Output, ErrorPayload>
    where
        Fut: Future<Output = Result<T, SessionApiError>>,
    {
        let reader = self.session_reader()?;
        let ops = required_session_ops_arc(ctx)?;
        let extension_id = ctx.require_extension_id()?;
        authorize_owned_root(operation, &reader, target_session_id, extension_id).await?;
        let access = SessionAccessPair::same(target_session_id);
        let result = call(ops, access).await.map_err(wire_payload)?;
        Ok(map_output(result))
    }

    pub(super) async fn submit_root_turn(
        &self,
        operation: HostOperation,
        wire_request: HostRootSubmitTurnRequest,
        ctx: &InvokeContext,
    ) -> Result<HostSubmitTurnOutput, ErrorPayload> {
        reject_wait_for_result_on_peer_thread(wire_request.wait_for_result, ctx)?;
        let target_session_id = wire_request.target_session_id;
        let user_prompt = wire_request.user_prompt;
        let wait_for_result = wire_request.wait_for_result;
        self.owned_root_call(
            operation,
            &target_session_id,
            ctx,
            move |ops, access| async move {
                let request = SubmitTurnRequest::for_session(access.target_session_id, user_prompt)
                    .wait_for_result(wait_for_result);
                ops.submit_turn(request).await
            },
            submit_turn_output,
        )
        .await
    }

    pub(super) async fn root_session_state(
        &self,
        operation: HostOperation,
        request: HostSessionTargetRequest,
        ctx: &InvokeContext,
    ) -> Result<HostSessionStateOutput, ErrorPayload> {
        self.owned_root_call(
            operation,
            &request.target_session_id,
            ctx,
            |ops, access| async move { ops.session_state(access.as_access()).await },
            session_state_output,
        )
        .await
    }

    pub(super) async fn dispose_root_session(
        &self,
        operation: HostOperation,
        request: HostSessionTargetRequest,
        ctx: &InvokeContext,
    ) -> Result<Acknowledgement, ErrorPayload> {
        self.owned_root_call(
            operation,
            &request.target_session_id,
            ctx,
            |ops, access| async move { ops.recycle_session(access.as_access()).await },
            |()| acknowledgement(),
        )
        .await
    }

    /// 把一个 session 分叉为归属调用扩展的新顶层会话。
    ///
    /// 授权:source 要么是调用扩展拥有的顶层会话(与其余 root 操作同一规则,
    /// 经 `authorize_owned_root`),要么就是本次调用的上下文会话——正在某个
    /// turn 内执行的扩展分叉它已在其中的对话。其余一律拒绝。产出的新 root
    /// 带 `source_extension` 归属,后续 submit/state/dispose 走既有授权。
    pub(super) async fn fork_root_session(
        &self,
        operation: HostOperation,
        request: HostForkRootSessionRequest,
        ctx: &InvokeContext,
    ) -> Result<HostCreateSessionOutput, ErrorPayload> {
        let ops = required_session_ops(ctx)?;
        let extension_id = ctx.require_extension_id()?.to_owned();
        let context_session = ctx
            .session_id
            .as_deref()
            .is_some_and(|session_id| session_id == request.source_session_id);
        if !context_session {
            let reader = self.session_reader()?;
            authorize_owned_root(
                operation,
                &reader,
                &request.source_session_id,
                &extension_id,
            )
            .await?;
        }
        let handle = ops
            .fork_session(ForkSessionRequest {
                source_session_id: request.source_session_id,
                at_cursor: request.at_cursor,
                source_extension: Some(extension_id),
            })
            .await
            .map_err(wire_payload)?;
        Ok(create_session_output(handle))
    }

    pub(super) async fn configure_root_session_model(
        &self,
        operation: HostOperation,
        request: HostConfigureSessionModelRequest,
        ctx: &InvokeContext,
    ) -> Result<HostConfigureSessionModelOutput, ErrorPayload> {
        let target = map_configure_model_target(&request)?;
        self.owned_root_call(
            operation,
            &request.target_session_id,
            ctx,
            move |ops, access| async move {
                ops.configure_session_model(access.as_access(), target)
                    .await
            },
            configure_model_output,
        )
        .await
    }
}

pub(super) async fn create_root_session(
    operation: HostOperation,
    request: HostCreateRootSessionRequest,
    ctx: &InvokeContext,
) -> Result<HostCreateSessionOutput, ErrorPayload> {
    let ops = required_session_ops(ctx)?;
    let (working_dir, explicit) = match request.working_dir {
        Some(dir) => (
            run_blocking_io(move || canonicalize_existing_dir(&dir)).await?,
            true,
        ),
        None => (ctx.require_working_dir(operation)?.to_owned(), false),
    };
    let request = CoreCreateRootSessionRequest {
        working_dir: working_dir.clone(),
        source_extension: Some(ctx.require_extension_id()?.to_owned()),
        system_prompt: request.system_prompt,
        model_preference: request.model_preference,
        tool_selection: request
            .tool_selection
            .map(|selection| map_tool_selection(selection, "tool_selection"))
            .transpose()?,
    };
    let handle = ops
        .create_root_session(request)
        .await
        .map_err(wire_payload)?;
    if explicit {
        tracing::info!(
            extension_id = %ctx.extension_id,
            working_dir = %working_dir,
            session_id = %handle.session_id,
            "extension created root session with explicit working_dir"
        );
    }
    Ok(create_session_output(handle))
}

/// 显式 `working_dir` 的边界校验：解析为规范的绝对路径且必须已存在为目录。
fn canonicalize_existing_dir(dir: &str) -> Result<String, ErrorPayload> {
    let canonicalized = std::fs::canonicalize(dir).map_err(|error| {
        ErrorPayload::new(
            WireErrorCode::InvalidInput,
            format!("working_dir {dir} is not an existing directory: {error}"),
        )
    })?;
    if !canonicalized.is_dir() {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            format!("working_dir {dir} is not a directory"),
        ));
    }
    Ok(
        astrcode_core::config::defaults::strip_windows_verbatim_prefix(
            &canonicalized.to_string_lossy(),
        ),
    )
}

async fn authorize_owned_root(
    operation: HostOperation,
    reader: &Arc<dyn SessionReader>,
    target_session_id: &str,
    extension_id: &str,
) -> Result<(), ErrorPayload> {
    let session_id = astrcode_core::types::SessionId::new(target_session_id);
    let model = storage_call(
        operation,
        reader.session_read_model_active_or_recycled(&session_id),
    )
    .await?;
    if model.identity.parent.is_none()
        && model.identity.source_extension.as_deref() == Some(extension_id)
    {
        return Ok(());
    }
    Err(ErrorPayload::new(
        WireErrorCode::PermissionDenied,
        "target session is not a top-level session owned by the calling extension",
    ))
}
