//! Session-scoped persisted tool-result reads.

use astrcode_core::tool::{
    ToolResultArtifactError,
    access::{HostResource, ResourceAccess},
};
use astrcode_extension_sdk::{
    host::{
        HostOperation, HostToolResultReadOutput,
        internal::{HostOperationGroup, operations},
    },
    wire::{ErrorPayload, WireErrorCode},
};

use super::{HostPayload, InvokeContext, backend_unavailable, enforce_resource_lease, route_ops};

pub(super) async fn invoke(
    operation: HostOperation,
    input: HostPayload,
    context: &InvokeContext,
) -> Result<HostPayload, ErrorPayload> {
    route_ops!(
        operation,
        input,
        HostOperationGroup::ToolResult,
        ToolResultRead => operations::ToolResultRead => |request| async move {
            enforce_resource_lease(
                operation,
                context,
                &[ResourceAccess::host(HostResource::ToolResultArtifact)],
            )?;
            let session_id = context.require_session_id(operation)?;
            let reader = context
                .tool_result_reader
                .as_ref()
                .ok_or_else(|| backend_unavailable("tool-result artifact reader is unavailable"))?;
            let slice = reader
                .read_tool_result_artifact(
                    &astrcode_core::types::SessionId::new(session_id),
                    &request.artifact_id,
                    request.byte_offset,
                    request.max_bytes,
                )
                .await
                .map_err(map_artifact_error)?;
            Ok(HostToolResultReadOutput {
                artifact_id: slice.artifact_id,
                bytes: slice.bytes,
                byte_offset: slice.byte_offset,
                returned_bytes: slice.returned_bytes,
                next_byte_offset: slice.next_byte_offset,
                has_more: slice.has_more,
                content: slice.content,
            })
        },
    )
}

fn map_artifact_error(error: ToolResultArtifactError) -> ErrorPayload {
    let code = match error {
        ToolResultArtifactError::InvalidId(_) | ToolResultArtifactError::InvalidRequest(_) => {
            WireErrorCode::InvalidInput
        },
        ToolResultArtifactError::NotFound(_) => WireErrorCode::ReadFailed,
        ToolResultArtifactError::Unsupported(_) => WireErrorCode::Unsupported,
        ToolResultArtifactError::Read(_) => WireErrorCode::ReadFailed,
    };
    ErrorPayload::new(code, error.to_string())
}
