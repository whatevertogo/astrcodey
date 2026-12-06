use std::{future::Future, sync::Arc};

use astrcode_core::tool::{
    CreateSessionRequest, SessionAccessPair, SessionApiError, SessionDeliveryOutcome,
    SessionOperations, SubmitTurnRequest,
};
use astrcode_extension_sdk::{
    host::{
        Acknowledgement, HostConfigureSessionModelOutput, HostConfigureSessionModelRequest,
        HostConfigureSessionToolsOutput, HostConfigureSessionToolsRequest, HostOperation,
        HostSessionCancelOutput, HostSessionDeliveryOutput, HostSessionExecutionView,
        HostSessionInputRequest,
    },
    session::tool_selection_to_dto,
    wire::{
        ErrorPayload, WireErrorCode,
        session::{
            HostCreateSessionOutput, HostCreateSessionRequest, HostRecycleSessionRequest,
            HostSessionReactivateOutput, HostSessionStateOutput, HostSessionTargetRequest,
            HostSubmitTurnOutput, HostSubmitTurnRequest,
        },
    },
};

use super::{
    create_session_output, map_configure_model_target, map_tool_selection, phase_output,
    reject_wait_for_result_on_peer_thread, required_session_ops, required_session_ops_arc,
    session_state_output, submit_turn_output,
};
use crate::host_router::{InvokeContext, acknowledgement, wire_payload};

pub(super) async fn create_session(
    operation: HostOperation,
    wire_request: HostCreateSessionRequest,
    ctx: &InvokeContext,
) -> Result<HostCreateSessionOutput, ErrorPayload> {
    let ops = required_session_ops(ctx)?;
    let parent = ctx.require_session_id(operation)?.to_owned();
    let request = CreateSessionRequest {
        name: wire_request.name,
        system_prompt: wire_request.system_prompt,
        model_preference: wire_request.model_preference,
        tool_selection: wire_request
            .tool_selection
            .map(|selection| map_tool_selection(selection, "tool_selection"))
            .transpose()?,
        source_extension: Some(ctx.extension_id.clone()),
        ephemeral: wire_request.ephemeral,
        tool_call_id: ctx.tool_call_id.clone(),
        fork_context: wire_request.fork_context,
        working_dir: wire_request.working_dir,
    };
    let handle = ops
        .create_session(&parent, request)
        .await
        .map_err(wire_payload)?;
    Ok(create_session_output(handle))
}

pub(super) async fn configure_tools(
    operation: HostOperation,
    request: HostConfigureSessionToolsRequest,
    ctx: &InvokeContext,
) -> Result<HostConfigureSessionToolsOutput, ErrorPayload> {
    let ops = required_session_ops(ctx)?;
    let access = session_access_from_id(operation, request.session_id, ctx)?;
    let selection = map_tool_selection(request.selection, "selection")?;
    let effective = ops
        .configure_tools(access.as_access(), selection)
        .await
        .map_err(wire_payload)?;
    Ok(HostConfigureSessionToolsOutput {
        selection: tool_selection_to_dto(effective),
    })
}

pub(super) async fn configure_session_model(
    operation: HostOperation,
    request: HostConfigureSessionModelRequest,
    ctx: &InvokeContext,
) -> Result<HostConfigureSessionModelOutput, ErrorPayload> {
    let target = map_configure_model_target(&request)?;
    session_target_call(
        operation,
        ctx,
        request.target_session_id,
        |ops, access| async move {
            ops.configure_session_model(access.as_access(), target)
                .await
        },
        |(selection, is_override)| HostConfigureSessionModelOutput {
            profile_name: selection.profile_name,
            model_id: selection.model,
            provider_kind: selection.provider_kind,
            is_override,
        },
    )
    .await
}

pub(super) async fn submit_turn(
    operation: HostOperation,
    wire_request: HostSubmitTurnRequest,
    ctx: &InvokeContext,
) -> Result<HostSubmitTurnOutput, ErrorPayload> {
    reject_wait_for_result_on_peer_thread(wire_request.wait_for_result, ctx)?;
    let ops = required_session_ops(ctx)?;
    let caller = ctx.require_session_id(operation)?.to_owned();
    let request = SubmitTurnRequest::for_child(
        caller,
        wire_request.target_session_id,
        wire_request.user_prompt,
    )
    .wait_for_result(wire_request.wait_for_result)
    .notify_parent_on_complete(wire_request.notify_parent_on_complete)
    .recycle_on_complete(wire_request.recycle_on_complete)
    .tool_call_id(ctx.tool_call_id.clone());
    let result = ops.submit_turn(request).await.map_err(wire_payload)?;
    Ok(submit_turn_output(result))
}

pub(super) async fn inject_input(
    operation: HostOperation,
    request: HostSessionInputRequest,
    ctx: &InvokeContext,
) -> Result<HostSessionDeliveryOutput, ErrorPayload> {
    deliver_session_input(operation, ctx, request, |ops, access, content| async move {
        ops.inject_message(access.as_access(), content).await
    })
    .await
}

pub(super) async fn queue_or_start_input(
    operation: HostOperation,
    request: HostSessionInputRequest,
    ctx: &InvokeContext,
) -> Result<HostSessionDeliveryOutput, ErrorPayload> {
    deliver_session_input(operation, ctx, request, |ops, access, content| async move {
        ops.queue_or_start(access.as_access(), content).await
    })
    .await
}

pub(super) async fn defer_context(
    operation: HostOperation,
    request: HostSessionInputRequest,
    ctx: &InvokeContext,
) -> Result<HostSessionDeliveryOutput, ErrorPayload> {
    deliver_session_input(operation, ctx, request, |ops, access, content| async move {
        ops.defer_context(access.as_access(), content).await
    })
    .await
}

pub(super) async fn interrupt_and_submit(
    operation: HostOperation,
    request: HostSessionInputRequest,
    ctx: &InvokeContext,
) -> Result<HostSessionDeliveryOutput, ErrorPayload> {
    deliver_session_input(operation, ctx, request, |ops, access, content| async move {
        ops.interrupt_and_submit(access.as_access(), content).await
    })
    .await
}

pub(super) async fn cancel_turn(
    operation: HostOperation,
    request: HostSessionTargetRequest,
    ctx: &InvokeContext,
) -> Result<HostSessionCancelOutput, ErrorPayload> {
    session_target_call(
        operation,
        ctx,
        request.target_session_id,
        |ops, access| async move { ops.cancel_turn(access.as_access()).await },
        |cancelled| HostSessionCancelOutput { cancelled },
    )
    .await
}

pub(super) async fn execution_view(
    operation: HostOperation,
    request: HostSessionTargetRequest,
    ctx: &InvokeContext,
) -> Result<HostSessionExecutionView, ErrorPayload> {
    session_target_call(
        operation,
        ctx,
        request.target_session_id,
        |ops, access| async move { ops.execution_view(access.as_access()).await },
        |view| HostSessionExecutionView {
            phase: phase_output(view.phase),
            active_turn_id: view.active_turn_id,
            queued_inputs: view.queued_inputs,
        },
    )
    .await
}

pub(super) async fn dispose_session(
    operation: HostOperation,
    request: HostRecycleSessionRequest,
    ctx: &InvokeContext,
) -> Result<Acknowledgement, ErrorPayload> {
    let ops = required_session_ops(ctx)?;
    let access = SessionAccessPair::new(ctx.require_session_id(operation)?, request.session_id);
    ops.recycle_session(access.as_access())
        .await
        .map_err(wire_payload)?;
    Ok(acknowledgement())
}

pub(super) async fn session_state(
    operation: HostOperation,
    request: HostSessionTargetRequest,
    ctx: &InvokeContext,
) -> Result<HostSessionStateOutput, ErrorPayload> {
    session_target_call(
        operation,
        ctx,
        request.target_session_id,
        |ops, access| async move { ops.session_state(access.as_access()).await },
        session_state_output,
    )
    .await
}

pub(super) async fn reactivate_session(
    operation: HostOperation,
    request: HostSessionTargetRequest,
    ctx: &InvokeContext,
) -> Result<HostSessionReactivateOutput, ErrorPayload> {
    let target_session_id = request.target_session_id.clone();
    session_target_call(
        operation,
        ctx,
        request.target_session_id,
        |ops, access| async move { ops.reactivate_session(access.as_access()).await },
        move |result| HostSessionReactivateOutput {
            session_id: target_session_id,
            reactivated: result.reactivated,
        },
    )
    .await
}

/// `session.control` 目标型操作的固定管线：取 session_ops、按 target session 提取访问对、
/// 调用给定 ops 方法并映射为契约输出。ops 方法与输出映射由调用点给出。
/// `call` 收 owned `Arc` 与 `SessionAccessPair`：借用形式要求 higher-ranked 生命周期，
/// 而方法引用/闭包无法对其泛化；拥有所有权的签名让返回的 future 类型与生命周期解耦。
async fn session_target_call<T, Output, Fut>(
    operation: HostOperation,
    ctx: &InvokeContext,
    target_session_id: String,
    call: impl FnOnce(Arc<dyn SessionOperations>, SessionAccessPair) -> Fut,
    map_output: impl FnOnce(T) -> Output,
) -> Result<Output, ErrorPayload>
where
    Fut: Future<Output = Result<T, SessionApiError>>,
{
    let ops = required_session_ops_arc(ctx)?;
    let access = session_access_from_id(operation, target_session_id, ctx)?;
    let result = call(ops, access).await.map_err(wire_payload)?;
    Ok(map_output(result))
}

/// 输入投递类操作（`inject_or_start`/`queue_or_start`/`defer_context`/`interrupt_and_submit`）
/// 共用的投递管线：校验顺序、访问对与 delivery outcome 映射完全一致，仅 ops 方法不同。
/// owned 参数的原因同 `session_target_call`。
async fn deliver_session_input<Fut>(
    operation: HostOperation,
    ctx: &InvokeContext,
    request: HostSessionInputRequest,
    deliver: impl FnOnce(Arc<dyn SessionOperations>, SessionAccessPair, String) -> Fut,
) -> Result<HostSessionDeliveryOutput, ErrorPayload>
where
    Fut: Future<Output = Result<SessionDeliveryOutcome, SessionApiError>>,
{
    let ops = required_session_ops_arc(ctx)?;
    let access = session_access_from_id(operation, request.target_session_id, ctx)?;
    let content = non_empty_session_content(request.content)?;
    let outcome = deliver(ops, access, content).await.map_err(wire_payload)?;
    Ok(session_delivery_outcome(outcome))
}

fn session_delivery_outcome(outcome: SessionDeliveryOutcome) -> HostSessionDeliveryOutput {
    match outcome {
        SessionDeliveryOutcome::Started { turn_id } => {
            HostSessionDeliveryOutput::Started { turn_id }
        },
        SessionDeliveryOutcome::Injected { turn_id } => {
            HostSessionDeliveryOutput::Injected { turn_id }
        },
        SessionDeliveryOutcome::Queued { queue_len } => {
            HostSessionDeliveryOutput::Queued { queue_len }
        },
    }
}

fn session_access_from_id(
    operation: HostOperation,
    target_session_id: String,
    ctx: &InvokeContext,
) -> Result<SessionAccessPair, ErrorPayload> {
    let caller = ctx.require_session_id(operation)?;
    if target_session_id.is_empty() {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            "target session id must not be empty",
        ));
    }
    Ok(SessionAccessPair::new(caller, target_session_id))
}

fn non_empty_session_content(content: String) -> Result<String, ErrorPayload> {
    if content.is_empty() {
        Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            "content must not be empty",
        ))
    } else {
        Ok(content)
    }
}
