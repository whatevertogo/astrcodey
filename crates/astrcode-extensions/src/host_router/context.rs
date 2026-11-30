//! Extension-scoped state and event capabilities.

use std::{
    collections::HashMap,
    io::Read as _,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

use astrcode_core::{
    config::defaults::extension_data_dir,
    event::{EventDeliveryReceipt, EventSendError},
};
use astrcode_extension_sdk::{
    extension::ExtensionError,
    host::{
        Acknowledgement, HOST_SESSION_STATE_VALUE_MAX_BYTES, HostEventEmitOutput,
        HostEventEmitRequest, HostOperation, HostSessionStateReadOutput,
        HostSessionStateReadRequest, HostSessionStateWriteRequest, internal::HostOperationGroup,
    },
    hostpaths::write_file_atomic,
    wire::{ErrorPayload, WireErrorCode},
};
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use super::{
    InvokeContext, acknowledgement, backend_unavailable, dispatch, emit_for_sink_confirmed,
    invalid_group_operation, io_error, run_blocking_io, run_blocking_io_to_completion,
};

#[derive(Default)]
pub(super) struct SessionStateWriteGates {
    gates: parking_lot::Mutex<HashMap<PathBuf, Weak<AsyncMutex<()>>>>,
}

impl SessionStateWriteGates {
    async fn lock(&self, path: &Path) -> OwnedMutexGuard<()> {
        self.gate(path).lock_owned().await
    }

    fn gate(&self, path: &Path) -> Arc<AsyncMutex<()>> {
        let mut gates = self.gates.lock();
        gates.retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = gates.get(path).and_then(Weak::upgrade) {
            return gate;
        }

        let gate = Arc::new(AsyncMutex::new(()));
        gates.insert(path.to_path_buf(), Arc::downgrade(&gate));
        gate
    }
}

pub(super) async fn invoke(
    operation: HostOperation,
    input: &Value,
    ctx: &InvokeContext,
    state_writes: &SessionStateWriteGates,
) -> Result<Value, ErrorPayload> {
    match operation {
        HostOperation::SessionStateRead => {
            dispatch(operation, input, |request| {
                read_state(request, ctx, state_writes)
            })
            .await
        },
        HostOperation::SessionStateWrite => {
            dispatch(operation, input, |request| {
                write_state(request, ctx, state_writes)
            })
            .await
        },
        HostOperation::EventEmit => {
            dispatch(operation, input, |request| emit_event(request, ctx)).await
        },
        _ => Err(invalid_group_operation(
            operation,
            HostOperationGroup::Context,
        )),
    }
}

async fn read_state(
    request: HostSessionStateReadRequest,
    ctx: &InvokeContext,
    state_writes: &SessionStateWriteGates,
) -> Result<HostSessionStateReadOutput, ErrorPayload> {
    let key = request.key;
    let base = ctx
        .session_store_dir
        .as_ref()
        .ok_or_else(|| backend_unavailable("session_store_dir missing"))?;
    let path = extension_data_dir(base, &ctx.extension_id).join(key);
    let state_guard = state_writes.lock(&path).await;
    let content = run_blocking_io(move || {
        let _state_guard = state_guard;
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(io_error(error));
            },
        };
        let mut bytes = Vec::new();
        file.take((HOST_SESSION_STATE_VALUE_MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(io_error)?;
        if bytes.len() > HOST_SESSION_STATE_VALUE_MAX_BYTES {
            return Err(ErrorPayload::new(
                WireErrorCode::StateTooLarge,
                format!("stored session state exceeds {HOST_SESSION_STATE_VALUE_MAX_BYTES} bytes"),
            ));
        }
        String::from_utf8(bytes).map(Some).map_err(io_error)
    })
    .await?;
    Ok(HostSessionStateReadOutput { content })
}

async fn write_state(
    request: HostSessionStateWriteRequest,
    ctx: &InvokeContext,
    state_writes: &SessionStateWriteGates,
) -> Result<Acknowledgement, ErrorPayload> {
    let key = request.key;
    let base = ctx
        .session_store_dir
        .as_ref()
        .ok_or_else(|| backend_unavailable("session_store_dir missing"))?;
    let content = request.content;
    let path = extension_data_dir(base, &ctx.extension_id).join(key);
    let write_guard = state_writes.lock(&path).await;
    run_blocking_io_to_completion(ctx.tasks.as_ref(), "session-state-write", move || {
        let _write_guard = write_guard;
        write_file_atomic(&path, &content).map_err(io_error)
    })
    .await?;
    Ok(acknowledgement())
}

async fn emit_event(
    request: HostEventEmitRequest,
    ctx: &InvokeContext,
) -> Result<HostEventEmitOutput, ErrorPayload> {
    let event_tx = ctx
        .event_tx
        .as_ref()
        .ok_or_else(|| backend_unavailable("event_tx not configured in context"))?;
    let receipt = emit_for_sink_confirmed(
        &ctx.extension_id,
        &ctx.event_declarations,
        event_tx,
        &request.event_type,
        request.schema_version,
        ctx.event_causation.clone(),
        request.payload,
    )
    .await
    .map_err(event_emit_error)?;
    Ok(match receipt {
        EventDeliveryReceipt::Accepted => HostEventEmitOutput::Accepted,
        EventDeliveryReceipt::LiveAccepted { event_id } => HostEventEmitOutput::LiveAccepted {
            event_id: event_id.into_string(),
        },
        EventDeliveryReceipt::Persisted { event_id, seq } => HostEventEmitOutput::Persisted {
            event_id: event_id.into_string(),
            seq,
        },
    })
}

fn event_emit_error(error: ExtensionError) -> ErrorPayload {
    match error {
        ExtensionError::EventSend(EventSendError::Full) => {
            ErrorPayload::new(WireErrorCode::PeerBusy, error.to_string()).retryable(true)
        },
        ExtensionError::EventSend(EventSendError::Closed) => {
            ErrorPayload::new(WireErrorCode::BackendUnavailable, error.to_string())
        },
        ExtensionError::EventSend(EventSendError::PublishFailed(_)) => {
            ErrorPayload::new(WireErrorCode::EmitFailed, error.to_string())
        },
        error => ErrorPayload::new(WireErrorCode::EmitFailed, error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use astrcode_extension_sdk::extension::internal::extension_tasks;

    use super::*;

    #[tokio::test]
    async fn read_state_serializes_with_same_path_write_gate() {
        let temp = tempfile::tempdir().unwrap();
        let gates = Arc::new(SessionStateWriteGates::default());
        let ctx = InvokeContext {
            extension_id: "ext-state".into(),
            session_store_dir: Some(temp.path().to_path_buf()),
            tasks: Some(extension_tasks("ext-state")),
            ..InvokeContext::default()
        };
        let same_path = extension_data_dir(temp.path(), "ext-state").join("active.json");
        write_state(
            HostSessionStateWriteRequest {
                key: "other.json".into(),
                content: "other-value".into(),
            },
            &ctx,
            &gates,
        )
        .await
        .unwrap();

        let held_write_guard = gates.lock(&same_path).await;
        let unrelated = read_state(
            HostSessionStateReadRequest {
                key: "other.json".into(),
            },
            &ctx,
            &gates,
        )
        .await
        .unwrap();
        assert_eq!(unrelated.content.as_deref(), Some("other-value"));

        let read_gates = Arc::clone(&gates);
        let read_ctx = ctx.clone();
        let mut blocked_read = tokio::spawn(async move {
            read_state(
                HostSessionStateReadRequest {
                    key: "active.json".into(),
                },
                &read_ctx,
                &read_gates,
            )
            .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut blocked_read)
                .await
                .is_err(),
            "read_state must wait while the same key's write gate is held"
        );

        write_file_atomic(&same_path, "committed-value").unwrap();
        drop(held_write_guard);

        let output = blocked_read.await.unwrap().unwrap();
        assert_eq!(output.content.as_deref(), Some("committed-value"));
    }
}
