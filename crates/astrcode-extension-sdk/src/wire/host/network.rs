//! Network wire contracts and boundary constants.

use base64::engine::general_purpose::STANDARD;

pub const HOST_NETWORK_MAX_BYTES: usize = 10 * 1024 * 1024;
pub const HOST_NETWORK_MAX_REQUEST_BODY_BYTES: usize = 10 * 1024 * 1024;
pub const HOST_NETWORK_DEFAULT_TIMEOUT_MS: u64 = 30_000;
pub const HOST_NETWORK_MAX_TIMEOUT_MS: u64 = 60_000;
pub(crate) const HOST_NETWORK_MAX_REQUEST_BODY_WIRE_CHARS: usize =
    HOST_NETWORK_MAX_REQUEST_BODY_BYTES.div_ceil(3) * 4;


use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::wire::operation::ValidateHostRequest;

/// Redirect behavior for `astrcode.network.client`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostNetworkRedirectPolicy {
    #[default]
    Follow,
    Manual,
}

/// Wire request for `astrcode.network.client`.
///
/// `body` is at most [`HOST_NETWORK_MAX_REQUEST_BODY_BYTES`], `max_bytes` is at most
/// [`HOST_NETWORK_MAX_BYTES`], and `timeout_ms` must lie in `1..=HOST_NETWORK_MAX_TIMEOUT_MS`.
/// `Manual` redirects still return the size-limited raw response body.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostNetworkRequest {
    pub url: String,
    #[serde(default = "default_network_method")]
    pub method: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        with = "bounded_request_body"
    )]
    pub body: Vec<u8>,
    #[serde(
        default = "default_network_max_bytes",
        deserialize_with = "deserialize_network_max_bytes"
    )]
    pub max_bytes: usize,
    #[serde(
        default = "default_network_timeout_ms",
        deserialize_with = "deserialize_network_timeout_ms"
    )]
    pub timeout_ms: u64,
    #[serde(default)]
    pub redirect_policy: HostNetworkRedirectPolicy,
}

impl HostNetworkRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            method: default_network_method(),
            headers: BTreeMap::new(),
            body: Vec::new(),
            max_bytes: default_network_max_bytes(),
            timeout_ms: default_network_timeout_ms(),
            redirect_policy: HostNetworkRedirectPolicy::default(),
        }
    }
}

impl ValidateHostRequest for HostNetworkRequest {
    fn validate(&self) -> Result<(), String> {
        if self.body.len() > HOST_NETWORK_MAX_REQUEST_BODY_BYTES {
            return Err(format!(
                "network request body exceeds {HOST_NETWORK_MAX_REQUEST_BODY_BYTES} bytes"
            ));
        }
        validate_network_max_bytes(self.max_bytes)?;
        validate_network_timeout_ms(self.timeout_ms)
    }
}

fn validate_network_max_bytes(max_bytes: usize) -> Result<(), String> {
    if max_bytes > HOST_NETWORK_MAX_BYTES {
        return Err(format!(
            "max_bytes must not exceed {HOST_NETWORK_MAX_BYTES}"
        ));
    }
    Ok(())
}

fn validate_network_timeout_ms(timeout_ms: u64) -> Result<(), String> {
    if !(1..=HOST_NETWORK_MAX_TIMEOUT_MS).contains(&timeout_ms) {
        return Err(format!(
            "timeout_ms must be between 1 and {HOST_NETWORK_MAX_TIMEOUT_MS}"
        ));
    }
    Ok(())
}

fn deserialize_network_max_bytes<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = usize::deserialize(deserializer)?;
    validate_network_max_bytes(value)
        .map(|()| value)
        .map_err(serde::de::Error::custom)
}

fn deserialize_network_timeout_ms<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = u64::deserialize(deserializer)?;
    validate_network_timeout_ms(value)
        .map(|()| value)
        .map_err(serde::de::Error::custom)
}

fn default_network_method() -> String {
    "GET".into()
}

const fn default_network_max_bytes() -> usize {
    HOST_NETWORK_MAX_BYTES
}

const fn default_network_timeout_ms() -> u64 {
    HOST_NETWORK_DEFAULT_TIMEOUT_MS
}

/// Wire response for `astrcode.network.client`.
///
/// `body` uses base64 on the wire; the author API always receives raw bytes. `headers` does not
/// preserve duplicate values of the same response header. The host limits global shared
/// concurrency, but the wire protocol does not promise extension-level fair quotas.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostNetworkResponse {
    /// Final URL after all constrained redirects.
    pub final_url: String,
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    #[serde(with = "base64_bytes")]
    pub body: Vec<u8>,
}

mod base64_bytes {
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

    use super::STANDARD;

    pub fn serialize<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let encoded = String::deserialize(deserializer)?;
        decode(&encoded).map_err(D::Error::custom)
    }

    pub(super) fn decode(encoded: &str) -> Result<Vec<u8>, base64::DecodeError> {
        STANDARD.decode(encoded)
    }
}

mod bounded_request_body {
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _, ser::Error as _};

    use super::{
        HOST_NETWORK_MAX_REQUEST_BODY_BYTES, HOST_NETWORK_MAX_REQUEST_BODY_WIRE_CHARS, base64_bytes,
    };

    pub fn serialize<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if bytes.len() > HOST_NETWORK_MAX_REQUEST_BODY_BYTES {
            return Err(S::Error::custom(format_args!(
                "network request body exceeds {HOST_NETWORK_MAX_REQUEST_BODY_BYTES} bytes"
            )));
        }
        base64_bytes::serialize(bytes, serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let encoded = String::deserialize(deserializer)?;
        if encoded.len() > HOST_NETWORK_MAX_REQUEST_BODY_WIRE_CHARS {
            return Err(D::Error::custom(format_args!(
                "encoded network request body exceeds {HOST_NETWORK_MAX_REQUEST_BODY_WIRE_CHARS} \
                 characters"
            )));
        }
        let bytes = base64_bytes::decode(&encoded).map_err(D::Error::custom)?;
        if bytes.len() > HOST_NETWORK_MAX_REQUEST_BODY_BYTES {
            return Err(D::Error::custom(format_args!(
                "network request body exceeds {HOST_NETWORK_MAX_REQUEST_BODY_BYTES} bytes"
            )));
        }
        Ok(bytes)
    }
}
