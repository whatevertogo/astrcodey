//! Session-state wire contracts and boundary constants.


use serde::{Deserialize, Serialize};

pub const HOST_SESSION_STATE_KEY_MAX_LENGTH: usize = 128;
pub const HOST_SESSION_STATE_VALUE_MAX_BYTES: usize = 1024 * 1024;


use super::{deserialize_bounded_utf8, serialize_bounded_utf8, validate_bounded_utf8};
use crate::wire::operation::ValidateHostRequest;

/// Request for extension-namespaced state in the current session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSessionStateReadRequest {
    #[serde(deserialize_with = "deserialize_session_state_key")]
    pub key: String,
}

/// Value stored under an extension-namespaced key in the current session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSessionStateReadOutput {
    pub content: Option<String>,
}

/// Write request for extension-namespaced state in the current session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostSessionStateWriteRequest {
    #[serde(deserialize_with = "deserialize_session_state_key")]
    pub key: String,
    #[serde(
        serialize_with = "serialize_session_state_content",
        deserialize_with = "deserialize_session_state_content"
    )]
    pub content: String,
}

impl ValidateHostRequest for HostSessionStateReadRequest {
    fn validate(&self) -> Result<(), String> {
        validate_session_state_key(&self.key)
    }
}

impl ValidateHostRequest for HostSessionStateWriteRequest {
    fn validate(&self) -> Result<(), String> {
        validate_session_state_key(&self.key)?;
        validate_bounded_utf8(
            &self.content,
            HOST_SESSION_STATE_VALUE_MAX_BYTES,
            "session state content",
        )
    }
}

/// Validate a session-state key as a safe single filename component.
pub fn validate_session_state_key(key: &str) -> Result<(), String> {
    if !key.is_empty()
        && key.len() <= HOST_SESSION_STATE_KEY_MAX_LENGTH
        && !matches!(key, "." | "..")
        && key.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || character == '-'
                || character == '_'
                || character == '.'
        })
    {
        Ok(())
    } else {
        Err("invalid session state key".to_owned())
    }
}

fn deserialize_session_state_key<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let key = String::deserialize(deserializer)?;
    validate_session_state_key(&key)
        .map(|()| key)
        .map_err(serde::de::Error::custom)
}

bounded_utf8_serde_fns!(
    serialize_session_state_content,
    deserialize_session_state_content,
    String,
    HOST_SESSION_STATE_VALUE_MAX_BYTES,
    "session state content"
);
