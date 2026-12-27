use std::{collections::HashMap, sync::Arc, time::Duration};

use astrcode_s5r_runtime::{
    InvocationCancellation,
    wire::{ErrorPayload, WireErrorCode},
};
use parking_lot::RwLock;

use crate::{
    extension_manifest::ExtensionRegistration,
    host_router::{HostRouter, InvokeContext},
};

pub(super) const MAX_REENTRANCY: u32 = 8;
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const STDERR_TAIL_BYTES: usize = 16 * 1024;

tokio::task_local! {
    static CALL_CHAIN_DEPTH: u32;
}

pub(super) fn current_call_chain_depth() -> u32 {
    CALL_CHAIN_DEPTH.try_with(|depth| *depth).unwrap_or(0)
}

pub(super) async fn with_call_chain_depth<F: std::future::Future>(
    depth: u32,
    future: F,
) -> F::Output {
    CALL_CHAIN_DEPTH.scope(depth, future).await
}

pub(super) struct StderrTaskGuard {
    task: Option<tokio::task::JoinHandle<()>>,
}

impl StderrTaskGuard {
    pub(super) fn new(task: Option<tokio::task::JoinHandle<()>>) -> Self {
        Self { task }
    }

    pub(super) async fn wait(&mut self) {
        let Some(task) = &mut self.task else {
            return;
        };
        match tokio::time::timeout(STDERR_DRAIN_TIMEOUT, &mut *task).await {
            Ok(Ok(())) => {},
            Ok(Err(error)) if !error.is_cancelled() => {
                tracing::warn!(%error, "S5R stderr drain task failed");
            },
            Ok(Err(_)) => {},
            Err(_) => {
                tracing::warn!("S5R stderr drain timed out after process termination");
                task.abort();
                let _ = task.await;
            },
        }
        self.task = None;
    }
}

impl Drop for StderrTaskGuard {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

#[derive(Clone)]
pub(super) struct ActiveInvokeContext {
    pub(super) context: InvokeContext,
    pub(super) depth: u32,
}

pub(super) struct HostInvokeState {
    pub(super) router: Arc<HostRouter>,
    pub(super) registration: ExtensionRegistration,
    pub(super) invoke_contexts: RwLock<HashMap<String, ActiveInvokeContext>>,
    pub(super) detached_invoke_context: RwLock<Option<InvokeContext>>,
}

pub(super) fn prepare_host_invoke(
    state: &HostInvokeState,
    operation: &str,
    parent_invoke_id: Option<&str>,
    cancellation: &InvocationCancellation,
) -> Result<(u32, InvokeContext), ErrorPayload> {
    if cancellation.is_cancelled() {
        return Err(ErrorPayload::new(
            WireErrorCode::Cancelled,
            "host invoke cancelled",
        ));
    }
    if !operation.starts_with("astrcode.") {
        return Err(ErrorPayload::new(
            WireErrorCode::UnknownCapability,
            format!("host does not provide capability {operation}"),
        ));
    }
    let parent_entry =
        parent_invoke_id.and_then(|parent_id| state.invoke_contexts.read().get(parent_id).cloned());
    let (parent_depth, mut context) = resolve_host_invoke_context(
        parent_invoke_id,
        parent_entry,
        state.detached_invoke_context.read().clone(),
    )?;
    let call_depth = parent_depth.saturating_add(1);
    if call_depth > MAX_REENTRANCY {
        return Err(ErrorPayload::new(
            WireErrorCode::ReentrancyExceeded,
            "reentrancy depth exceeded",
        ));
    }
    context.extension_id = state.registration.extension_id.clone();
    context.declared_capabilities = state.registration.capabilities.clone();
    // 有父调用 ⇒ 调用发生在 handler 上下文,可能持有 admission permit(Sequential handler
    // 占满全部 permit),此时 wait_for_result 等待的 turn 若需回调本扩展会形成互等;
    // 无父调用 ⇒ 来自扩展后台任务,不持有 permit,允许同步等待。
    context.on_peer_io_thread = parent_invoke_id.is_some();
    let inbound_token = cancellation.cancellation_token();
    context.cancel_token = Some(match context.cancel_token.take() {
        Some(parent_token) => {
            let combined = inbound_token.child_token();
            if parent_token.is_cancelled() {
                combined.cancel();
            } else if !combined.is_cancelled() {
                let linked = combined.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        _ = parent_token.cancelled() => linked.cancel(),
                        _ = linked.cancelled() => {},
                    }
                });
            }
            combined
        },
        None => inbound_token,
    });
    Ok((call_depth, context))
}

fn resolve_host_invoke_context(
    parent_invoke_id: Option<&str>,
    parent_entry: Option<ActiveInvokeContext>,
    detached_context: Option<InvokeContext>,
) -> Result<(u32, InvokeContext), ErrorPayload> {
    match parent_invoke_id {
        Some(parent_id) => parent_entry
            .map(|entry| (entry.depth, entry.context))
            .ok_or_else(|| {
                ErrorPayload::new(
                    WireErrorCode::UnknownParentInvoke,
                    format!("parent invoke {parent_id} is no longer active"),
                )
            }),
        None => detached_context.map(|context| (0, context)).ok_or_else(|| {
            ErrorPayload::new(
                WireErrorCode::BackendUnavailable,
                "extension host context is not ready until startup completes",
            )
        }),
    }
}

pub(super) async fn drain_stderr<R>(mut stderr: R, extension_id: String)
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt as _;

    let mut tail = Vec::new();
    let mut dropped_bytes = 0usize;
    let mut buffer = [0_u8; 4096];
    loop {
        match stderr.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => append_stderr_tail(&mut tail, &mut dropped_bytes, &buffer[..read]),
            Err(error) => {
                tracing::warn!(%extension_id, %error, "S5R stderr read failed");
                break;
            },
        }
    }
    if !tail.is_empty() {
        tracing::warn!(
            %extension_id,
            dropped_bytes,
            stderr = %String::from_utf8_lossy(&tail),
            "S5R extension stderr"
        );
    }
}

fn append_stderr_tail(tail: &mut Vec<u8>, dropped_bytes: &mut usize, chunk: &[u8]) {
    tail.extend_from_slice(chunk);
    if tail.len() > STDERR_TAIL_BYTES {
        let overflow = tail.len() - STDERR_TAIL_BYTES;
        tail.drain(..overflow);
        *dropped_bytes = dropped_bytes.saturating_add(overflow);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state() -> HostInvokeState {
        HostInvokeState {
            router: Arc::new(HostRouter::from_backends(
                crate::host_router::HostBackends::default(),
            )),
            registration: ExtensionRegistration {
                services: Vec::new(),
                service_dependencies: Vec::new(),
                service_permissions: Vec::new(),
                extension_id: "ext".into(),
                version: "0.0.0".into(),
                required_transport_features: vec![],
                capabilities: vec![],
                tools: vec![],
                commands: vec![],
                subscriptions: vec![],
                http_routes: vec![],
                workbench_views: vec![],
                has_config_view: false,
                has_config_update: false,
            },
            invoke_contexts: RwLock::new(HashMap::new()),
            detached_invoke_context: RwLock::new(Some(InvokeContext::default())),
        }
    }

    #[test]
    fn handler_context_marker_tracks_parent_invoke_presence() {
        let state = test_state();
        let cancellation = InvocationCancellation::default();

        let (depth, context) =
            prepare_host_invoke(&state, "astrcode.session.root.state", None, &cancellation)
                .expect("detached invoke");
        assert_eq!(depth, 1);
        assert!(
            !context.on_peer_io_thread,
            "background invoke holds no admission permit"
        );

        state.invoke_contexts.write().insert(
            "parent-1".into(),
            ActiveInvokeContext {
                context: InvokeContext::default(),
                depth: 0,
            },
        );
        let (depth, context) = prepare_host_invoke(
            &state,
            "astrcode.session.root.state",
            Some("parent-1"),
            &cancellation,
        )
        .expect("nested invoke");
        assert_eq!(depth, 1);
        assert!(
            context.on_peer_io_thread,
            "handler invoke may hold an admission permit"
        );
    }

    #[tokio::test]
    async fn parallel_host_invokes_succeed_while_reentrant_chain_enforces_depth_limit() {
        let state = test_state();
        let cancellation = InvocationCancellation::default();

        state.invoke_contexts.write().insert(
            "root-call".into(),
            ActiveInvokeContext {
                context: InvokeContext::default(),
                depth: 0,
            },
        );

        // Many parallel non-reentrant host calls from the same handler or background tasks
        // all execute at depth 1 and must not falsely trip `ReentrancyExceeded`.
        for _ in 0..(MAX_REENTRANCY * 3) {
            let (depth, _) = prepare_host_invoke(
                &state,
                "astrcode.session.root.state",
                Some("root-call"),
                &cancellation,
            )
            .expect("parallel handler host calls must not be rejected");
            assert_eq!(depth, 1);

            let (detached_depth, _) =
                prepare_host_invoke(&state, "astrcode.session.root.state", None, &cancellation)
                    .expect("parallel detached host calls must not be rejected");
            assert_eq!(detached_depth, 1);
        }

        // True reentrant call chain propagates depth through task-local scope and rejects
        // exceeding MAX_REENTRANCY.
        assert_eq!(current_call_chain_depth(), 0);
        let propagated = with_call_chain_depth(3, async { current_call_chain_depth() }).await;
        assert_eq!(propagated, 3);

        state.invoke_contexts.write().insert(
            "depth-max-minus-1".into(),
            ActiveInvokeContext {
                context: InvokeContext::default(),
                depth: MAX_REENTRANCY - 1,
            },
        );
        let (depth, _) = prepare_host_invoke(
            &state,
            "astrcode.session.root.state",
            Some("depth-max-minus-1"),
            &cancellation,
        )
        .expect("call at MAX_REENTRANCY depth must still be admitted");
        assert_eq!(depth, MAX_REENTRANCY);

        state.invoke_contexts.write().insert(
            "depth-at-max".into(),
            ActiveInvokeContext {
                context: InvokeContext::default(),
                depth: MAX_REENTRANCY,
            },
        );
        let err = prepare_host_invoke(
            &state,
            "astrcode.session.root.state",
            Some("depth-at-max"),
            &cancellation,
        )
        .err()
        .expect("reentrant chain exceeding MAX_REENTRANCY must be rejected");
        assert_eq!(err.code, WireErrorCode::ReentrancyExceeded.as_str());
    }
}
