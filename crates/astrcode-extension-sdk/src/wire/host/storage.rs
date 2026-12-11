//! Plugin-scoped persistent KV storage wire contracts and boundary validators.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::wire::operation::ValidateHostRequest;

pub const HOST_STORAGE_KEY_MAX_LEN: usize = 128;
pub const HOST_STORAGE_VALUE_MAX_BYTES: usize = 1024 * 1024;

/// Validate a plugin KV storage key as a safe single filename component.
pub fn validate_storage_key(key: &str) -> Result<(), String> {
    if key.is_empty() {
        return Err("storage key must not be empty".to_owned());
    }
    if key.len() > HOST_STORAGE_KEY_MAX_LEN {
        return Err(format!(
            "storage key exceeds {HOST_STORAGE_KEY_MAX_LEN} bytes"
        ));
    }
    if matches!(key, "." | "..") {
        return Err(format!("storage key `{key}` is not allowed"));
    }
    if !key
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return Err(
            "storage key may only contain ASCII letters, digits, '.', '_', or '-'".to_owned(),
        );
    }
    Ok(())
}

/// Request to read a JSON value by key from extension-scoped persistent KV storage.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostStorageGetRequest {
    #[serde(deserialize_with = "deserialize_storage_key")]
    pub key: String,
}

/// Response from reading a JSON value in extension-scoped KV storage.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HostStorageGetOutput {
    pub value: Option<Value>,
}

/// Request to store a JSON value by key in extension-scoped persistent KV storage.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HostStorageSetRequest {
    #[serde(deserialize_with = "deserialize_storage_key")]
    pub key: String,
    #[serde(deserialize_with = "deserialize_storage_value")]
    pub value: Value,
}

/// Request to remove a key from extension-scoped persistent KV storage.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostStorageDeleteRequest {
    #[serde(deserialize_with = "deserialize_storage_key")]
    pub key: String,
}

/// Response indicating whether the targeted key existed prior to deletion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostStorageDeleteOutput {
    pub deleted: bool,
}

/// Request to list keys stored for the calling extension, optionally filtered by prefix.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostStorageListRequest {
    #[serde(default)]
    pub prefix: Option<String>,
}

/// Response containing sorted keys stored for the calling extension.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostStorageListOutput {
    pub keys: Vec<String>,
}

impl ValidateHostRequest for HostStorageGetRequest {
    fn validate(&self) -> Result<(), String> {
        validate_storage_key(&self.key)
    }
}

impl ValidateHostRequest for HostStorageSetRequest {
    fn validate(&self) -> Result<(), String> {
        validate_storage_key(&self.key)?;
        validate_storage_value(&self.value)
    }
}

impl ValidateHostRequest for HostStorageDeleteRequest {
    fn validate(&self) -> Result<(), String> {
        validate_storage_key(&self.key)
    }
}

fn validate_storage_value(value: &Value) -> Result<(), String> {
    let bytes = crate::serialized_json_len(value)
        .map_err(|error| format!("storage value could not be serialized: {error}"))?;
    if bytes > HOST_STORAGE_VALUE_MAX_BYTES {
        return Err(format!(
            "storage value exceeds {HOST_STORAGE_VALUE_MAX_BYTES} bytes"
        ));
    }
    Ok(())
}

fn deserialize_storage_key<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let key = String::deserialize(deserializer)?;
    validate_storage_key(&key)
        .map(|()| key)
        .map_err(serde::de::Error::custom)
}

fn deserialize_storage_value<'de, D>(deserializer: D) -> Result<Value, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    validate_storage_value(&value)
        .map(|()| value)
        .map_err(serde::de::Error::custom)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn storage_key_validation_accepts_safe_names_and_rejects_traversal() {
        for valid in ["config", "user.prefs_v1-a", "a", &"k".repeat(128)] {
            assert!(validate_storage_key(valid).is_ok(), "expected ok: {valid}");
        }
        for invalid in [
            "",
            ".",
            "..",
            "../escape",
            "nested/key",
            "nested\\key",
            "has space",
            "non_ascii_键",
            &"k".repeat(129),
        ] {
            assert!(
                validate_storage_key(invalid).is_err(),
                "expected err: {invalid}"
            );
        }
    }

    #[test]
    fn storage_wire_contracts_round_trip_and_reject_unknown_fields() {
        let get_req = HostStorageGetRequest {
            key: "prefs.theme".into(),
        };
        let get_json = serde_json::to_value(&get_req).unwrap();
        assert_eq!(
            serde_json::from_value::<HostStorageGetRequest>(get_json).unwrap(),
            get_req
        );
        assert!(serde_json::from_value::<HostStorageGetRequest>(json!({ "key": "../x" })).is_err());

        let set_req = HostStorageSetRequest {
            key: "prefs.theme".into(),
            value: json!({ "dark": true }),
        };
        let set_json = serde_json::to_value(&set_req).unwrap();
        assert_eq!(
            serde_json::from_value::<HostStorageSetRequest>(set_json).unwrap(),
            set_req
        );
        let oversized = HostStorageSetRequest {
            key: "big".into(),
            value: Value::String("x".repeat(HOST_STORAGE_VALUE_MAX_BYTES + 1)),
        };
        assert!(oversized.validate().is_err());
        assert!(
            serde_json::from_value::<HostStorageSetRequest>(json!({
                "key": "big",
                "value": "x".repeat(HOST_STORAGE_VALUE_MAX_BYTES + 1),
            }))
            .is_err()
        );

        let del_out = HostStorageDeleteOutput { deleted: true };
        assert_eq!(
            serde_json::from_value::<HostStorageDeleteOutput>(
                serde_json::to_value(&del_out).unwrap()
            )
            .unwrap(),
            del_out
        );

        let list_req: HostStorageListRequest = serde_json::from_value(json!({})).unwrap();
        assert_eq!(list_req.prefix, None);
        assert!(serde_json::from_value::<HostStorageListRequest>(json!({ "extra": 1 })).is_err());
    }
}
