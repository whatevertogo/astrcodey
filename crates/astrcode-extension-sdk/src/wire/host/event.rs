//! Wire contracts for `astrcode.event.emit`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{deserialize_non_empty_string, validate_non_empty_string};
use crate::wire::operation::ValidateHostRequest;

/// Typed request used by worker extensions to emit a declared event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HostEventEmitRequest {
    #[serde(deserialize_with = "deserialize_non_empty_event_type")]
    pub event_type: String,
    #[serde(deserialize_with = "deserialize_positive_schema_version")]
    pub schema_version: u32,
    pub payload: Value,
}

/// Publication state returned by the host after an extension event emit request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "status",
    content = "publication",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum HostEventEmitOutput {
    Accepted,
    LiveAccepted { event_id: String },
    Persisted { event_id: String, seq: u64 },
}

/// Shared non-empty string validation core; `deserialize_with` needs a no-argument function
/// path, so each field keeps a thin wrapper.
fn deserialize_non_empty_event_type<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_non_empty_string(deserializer, "event_type")
}

impl ValidateHostRequest for HostEventEmitRequest {
    fn validate(&self) -> Result<(), String> {
        validate_non_empty_string(&self.event_type, "event_type")?;
        validate_positive_schema_version(self.schema_version)
    }
}

fn validate_positive_schema_version(schema_version: u32) -> Result<(), String> {
    if schema_version == 0 {
        Err("schema_version must be greater than zero".to_owned())
    } else {
        Ok(())
    }
}

fn deserialize_positive_schema_version<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let schema_version = u32::deserialize(deserializer)?;
    validate_positive_schema_version(schema_version)
        .map(|()| schema_version)
        .map_err(serde::de::Error::custom)
}
