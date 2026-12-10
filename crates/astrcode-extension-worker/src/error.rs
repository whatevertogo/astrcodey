//! Lossless error mapping from SDK registration/execution errors to S5R `ErrorPayload`.

use astrcode_extension_sdk::{
    extension::{ExtensionError, RegistrationError},
    wire::WireErrorCode,
};
use astrcode_s5r_runtime::{PeerError, wire::protocol::ErrorPayload};

pub(crate) fn registration_error_to_payload(error: RegistrationError) -> ErrorPayload {
    match error {
        RegistrationError::MissingCapability { .. } => {
            ErrorPayload::new(WireErrorCode::PermissionDenied, error.to_string())
        },
        RegistrationError::InvalidLifecycleMode { .. } => {
            ErrorPayload::new(WireErrorCode::InvalidHookMode, error.to_string())
        },
        RegistrationError::Invalid { .. } => {
            ErrorPayload::new(WireErrorCode::InvalidHookRegistration, error.to_string())
        },
    }
}

pub(crate) fn extension_error_to_payload(error: ExtensionError) -> ErrorPayload {
    match error {
        ExtensionError::Host(host) => ErrorPayload::from(host),
        ExtensionError::InvalidInput { message, hint, .. } => {
            let payload = ErrorPayload::new(WireErrorCode::InvalidInput, message);
            match hint {
                Some(hint) => payload.with_hint(hint),
                None => payload,
            }
        },
        ExtensionError::Config(err) => {
            ErrorPayload::new(WireErrorCode::InvalidInput, err.to_string())
        },
        ExtensionError::Path(err) => {
            ErrorPayload::new(WireErrorCode::ContextUnavailable, err.to_string())
        },
        ExtensionError::EventSend(err) => {
            ErrorPayload::new(WireErrorCode::DispatchFailed, err.to_string())
        },
        ExtensionError::NotFound(message) => {
            ErrorPayload::new(WireErrorCode::UnknownHandler, message)
        },
        ExtensionError::Timeout(ms) => {
            ErrorPayload::new(WireErrorCode::Timeout, format!("timed out after {ms}ms"))
        },
        ExtensionError::Cancelled => {
            ErrorPayload::new(WireErrorCode::Cancelled, "operation cancelled")
        },
        ExtensionError::Draining { extension_id } => ErrorPayload::new(
            WireErrorCode::ExtensionDraining,
            format!("extension {extension_id} is draining"),
        ),
        ExtensionError::Blocked { reason } => {
            ErrorPayload::new(WireErrorCode::PermissionDenied, reason)
        },
        ExtensionError::MissingCapability { .. } => {
            ErrorPayload::new(WireErrorCode::PermissionDenied, error.to_string())
        },
        ExtensionError::InvalidLifecycleMode { .. } => {
            ErrorPayload::new(WireErrorCode::InvalidHookMode, error.to_string())
        },
        ExtensionError::ToolConflict { .. } | ExtensionError::InvalidRegistration { .. } => {
            ErrorPayload::new(WireErrorCode::InvalidHookRegistration, error.to_string())
        },
        ExtensionError::Internal(message) => {
            ErrorPayload::new(WireErrorCode::InternalError, message)
        },
    }
}

pub(crate) fn peer_error_to_payload(error: PeerError) -> ErrorPayload {
    match error {
        PeerError::Remote(error) => error,
        error => ErrorPayload::new(WireErrorCode::Transport, error.to_string()),
    }
}

pub(crate) fn serialize_error(context: &str, error: impl std::fmt::Display) -> ErrorPayload {
    ErrorPayload::new(
        WireErrorCode::SerializationFailed,
        format!("serialize {context}: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draining_error_maps_to_extension_draining_wire_code() {
        let payload = extension_error_to_payload(ExtensionError::Draining {
            extension_id: "demo".into(),
        });
        assert_eq!(payload.code_enum(), Some(WireErrorCode::ExtensionDraining));
    }
}
