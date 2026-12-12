//! Custom-event declarations shared by in-process extensions and S5R manifests.

use serde::{Deserialize, Serialize};

pub const DEFAULT_CUSTOM_EVENT_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_CUSTOM_EVENT_MAX_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_CUSTOM_EVENT_PAYLOAD_BYTES: usize = 1024 * 1024;

/// Live UI/client fan-out scope selected once in the producer declaration.
///
/// Custom events are ephemeral live notifications (never persisted to the session event log).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomEventDelivery {
    SessionLive,
    GlobalLive,
}

/// Custom-event type declared by an extension.
///
/// The runtime rejects undeclared event types and payloads above this declaration's limit.
/// The source extension id is host-attributed and is therefore not part of this value.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomEventDeclaration {
    pub event_type: String,
    pub schema_version: u32,
    pub delivery: CustomEventDelivery,
    pub max_payload_bytes: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_event_contracts_are_strict() {
        let declaration = serde_json::json!({
            "event_type": "test.completed",
            "schema_version": 1,
            "delivery": "global_live",
            "max_payload_bytes": 1024
        });
        assert_eq!(
            serde_json::from_value::<CustomEventDeclaration>(declaration.clone())
                .unwrap()
                .delivery,
            CustomEventDelivery::GlobalLive
        );

        for field in [
            "event_type",
            "schema_version",
            "delivery",
            "max_payload_bytes",
        ] {
            let mut incomplete = declaration.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<CustomEventDeclaration>(incomplete).is_err(),
                "missing {field} must be rejected"
            );
        }

        let mut unknown = declaration;
        unknown["unexpected"] = serde_json::Value::Bool(true);
        assert!(serde_json::from_value::<CustomEventDeclaration>(unknown).is_err());
    }
}
