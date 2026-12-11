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
    extension::{ExtensionError, ExtensionTasks},
    host::{
        Acknowledgement, HOST_SESSION_STATE_VALUE_MAX_BYTES, HostEventEmitOutput,
        HostEventEmitRequest, HostOperation, HostSessionStateReadOutput,
        HostSessionStateReadRequest, HostSessionStateWriteRequest,
        internal::{HostOperationGroup, operations},
        validate_session_state_key,
    },
    hostpaths::write_file_atomic,
    wire::{ErrorPayload, WireErrorCode},
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use super::{
    HostPayload, InvokeContext, acknowledgement, backend_unavailable, emit_for_sink_confirmed,
    io_error, route_ops, run_blocking_io, run_blocking_io_to_completion,
};

#[derive(Default)]
pub(super) struct SessionStateWriteGates {
    gates: parking_lot::Mutex<HashMap<PathBuf, Weak<AsyncMutex<()>>>>,
}

impl SessionStateWriteGates {
    pub(super) async fn lock(&self, path: &Path) -> OwnedMutexGuard<()> {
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

pub(super) async fn read_gated_bounded_bytes(
    path: &Path,
    max_bytes: usize,
    label: &'static str,
    write_gates: &SessionStateWriteGates,
) -> Result<Option<Vec<u8>>, ErrorPayload> {
    let guard = write_gates.lock(path).await;
    let path = path.to_path_buf();
    run_blocking_io(move || {
        let _guard = guard;
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error(error)),
        };
        let mut bytes = Vec::new();
        file.take((max_bytes + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(io_error)?;
        if bytes.len() > max_bytes {
            return Err(ErrorPayload::new(
                WireErrorCode::StateTooLarge,
                format!("{label} exceeds {max_bytes} bytes"),
            ));
        }
        Ok(Some(bytes))
    })
    .await
}

pub(super) async fn write_gated_atomic(
    path: &Path,
    serialized: String,
    task_name: &'static str,
    tasks: Option<&ExtensionTasks>,
    write_gates: &SessionStateWriteGates,
) -> Result<(), ErrorPayload> {
    let guard = write_gates.lock(path).await;
    let path = path.to_path_buf();
    run_blocking_io_to_completion(tasks, task_name, move || {
        let _guard = guard;
        write_file_atomic(&path, &serialized).map_err(io_error)
    })
    .await
}

pub(super) async fn invoke(
    operation: HostOperation,
    input: HostPayload,
    ctx: &InvokeContext,
    state_writes: &SessionStateWriteGates,
) -> Result<HostPayload, ErrorPayload> {
    route_ops!(
        operation,
        input,
        HostOperationGroup::Context,
        SessionStateRead => operations::SessionStateRead => |request| read_state(request, ctx, state_writes),
        SessionStateWrite => operations::SessionStateWrite => |request| write_state(request, ctx, state_writes),
        EventEmit => operations::EventEmit => |request| emit_event(request, ctx),
    )
}

async fn read_state(
    request: HostSessionStateReadRequest,
    ctx: &InvokeContext,
    state_writes: &SessionStateWriteGates,
) -> Result<HostSessionStateReadOutput, ErrorPayload> {
    let extension_id = ctx.require_extension_id()?;
    validate_session_state_key(&request.key)
        .map_err(|message| ErrorPayload::new(WireErrorCode::InvalidInput, message))?;
    let base = ctx
        .session_store_dir
        .as_ref()
        .ok_or_else(|| backend_unavailable("session_store_dir missing"))?;
    let path = extension_data_dir(base, extension_id).join(request.key);
    let content = read_gated_bounded_bytes(
        &path,
        HOST_SESSION_STATE_VALUE_MAX_BYTES,
        "stored session state",
        state_writes,
    )
    .await?
    .map(|bytes| String::from_utf8(bytes).map_err(io_error))
    .transpose()?;
    Ok(HostSessionStateReadOutput { content })
}

async fn write_state(
    request: HostSessionStateWriteRequest,
    ctx: &InvokeContext,
    state_writes: &SessionStateWriteGates,
) -> Result<Acknowledgement, ErrorPayload> {
    let extension_id = ctx.require_extension_id()?;
    validate_session_state_key(&request.key)
        .map_err(|message| ErrorPayload::new(WireErrorCode::InvalidInput, message))?;
    if request.content.len() > HOST_SESSION_STATE_VALUE_MAX_BYTES {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            format!(
                "session state content exceeds {HOST_SESSION_STATE_VALUE_MAX_BYTES} UTF-8 bytes"
            ),
        ));
    }
    let base = ctx
        .session_store_dir
        .as_ref()
        .ok_or_else(|| backend_unavailable("session_store_dir missing"))?;
    let path = extension_data_dir(base, extension_id).join(request.key);
    write_gated_atomic(
        &path,
        request.content,
        "session-state-write",
        ctx.tasks.as_ref(),
        state_writes,
    )
    .await?;
    Ok(acknowledgement())
}

async fn emit_event(
    request: HostEventEmitRequest,
    ctx: &InvokeContext,
) -> Result<HostEventEmitOutput, ErrorPayload> {
    let extension_id = ctx.require_extension_id()?;
    let event_tx = ctx
        .event_tx
        .as_ref()
        .ok_or_else(|| backend_unavailable("event_tx not configured in context"))?;
    let receipt = emit_for_sink_confirmed(
        extension_id,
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
