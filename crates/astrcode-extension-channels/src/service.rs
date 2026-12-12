//! Versioned Plugin Services (`channels.message.*@1`) exposing channel-owned
//! AstrCode message <-> external platform message identity lookups.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use astrcode_extension_sdk::{
    config::non_empty_trimmed,
    extension::{ExtensionError, ServiceContext, ServiceHandler},
    host::HostError,
    wire::WireErrorCode,
};
use parking_lot::Mutex as ParkingMutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    http_api::ChannelsRuntime,
    message_store::{
        ChannelMessageBinding, MAX_BATCH_GET_IDS, ResolveChannelMessageQuery, ResolveScope,
    },
};

pub(crate) const SVC_MESSAGE_BATCH_GET: &str = "channels.message.batch_get@1";
pub(crate) const SVC_MESSAGE_RESOLVE: &str = "channels.message.resolve@1";

pub(crate) struct ChannelsMessageService {
    pub(crate) key: &'static str,
    pub(crate) runtime: Arc<ParkingMutex<Option<Arc<ChannelsRuntime>>>>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct ChannelMessageBindingDto {
    session_id: String,
    message_id: String,
    direction: &'static str,
    umo: String,
    platform: String,
    instance_id: String,
    chat_kind: String,
    chat_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    platform_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sender_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to_platform_message_id: Option<String>,
    chunk_index: u32,
    created_at: String,
}

impl From<ChannelMessageBinding> for ChannelMessageBindingDto {
    fn from(binding: ChannelMessageBinding) -> Self {
        Self {
            session_id: binding.session_id,
            message_id: binding.message_id,
            direction: binding.direction.as_str(),
            umo: binding.umo,
            platform: binding.platform,
            instance_id: binding.instance_id,
            chat_kind: binding.chat_kind,
            chat_id: binding.chat_id,
            platform_message_id: binding.platform_message_id,
            sender_id: binding.sender_id,
            reply_to_platform_message_id: binding.reply_to_platform_message_id,
            chunk_index: binding.chunk_index,
            created_at: binding.created_at,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BatchGetRequest {
    session_id: String,
    message_ids: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchGetResponse {
    session_id: String,
    messages: BTreeMap<String, Vec<ChannelMessageBindingDto>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResolveRequest {
    platform_message_id: String,
    #[serde(default)]
    umo: Option<String>,
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    instance_id: Option<String>,
    #[serde(default)]
    chat_kind: Option<String>,
    #[serde(default)]
    chat_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ResolveResponse {
    matches: Vec<ChannelMessageBindingDto>,
}

#[async_trait::async_trait]
impl ServiceHandler for ChannelsMessageService {
    async fn invoke(&self, _ctx: ServiceContext, input: Value) -> Result<Value, HostError> {
        let runtime = self
            .runtime
            .lock()
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| {
                HostError::new(
                    WireErrorCode::BackendUnavailable,
                    "channels runtime is not started",
                )
            })?;
        match self.key {
            SVC_MESSAGE_BATCH_GET => handle_batch_get(&runtime, input).await,
            SVC_MESSAGE_RESOLVE => handle_resolve(&runtime, input).await,
            other => Err(HostError::new(
                WireErrorCode::DispatchFailed,
                format!("unhandled service key {other}"),
            )),
        }
    }
}

async fn handle_batch_get(runtime: &ChannelsRuntime, input: Value) -> Result<Value, HostError> {
    let req: BatchGetRequest = serde_json::from_value(input)
        .map_err(|error| HostError::new(WireErrorCode::InvalidInput, error.to_string()))?;
    let Some(session_id) = non_empty_trimmed(Some(req.session_id.as_str())) else {
        return Err(HostError::new(
            WireErrorCode::InvalidInput,
            "sessionId must not be empty",
        ));
    };
    if req.message_ids.len() > MAX_BATCH_GET_IDS {
        return Err(HostError::new(
            WireErrorCode::InvalidInput,
            format!("messageIds exceeds maximum batch size of {MAX_BATCH_GET_IDS}"),
        ));
    }

    let mut seen = HashSet::with_capacity(req.message_ids.len());
    let mut normalized_ids = Vec::with_capacity(req.message_ids.len());
    for raw_id in &req.message_ids {
        let Some(trimmed) = non_empty_trimmed(Some(raw_id.as_str())) else {
            return Err(HostError::new(
                WireErrorCode::InvalidInput,
                "messageIds must not contain empty entries",
            ));
        };
        if seen.insert(trimmed.clone()) {
            normalized_ids.push(trimmed);
        }
    }

    let grouped = runtime
        .router
        .message_store()
        .batch_get_async(session_id.clone(), normalized_ids)
        .await
        .map_err(map_ext_err)?;
    let messages = grouped
        .into_iter()
        .map(|(message_id, bindings)| {
            (
                message_id,
                bindings
                    .into_iter()
                    .map(ChannelMessageBindingDto::from)
                    .collect(),
            )
        })
        .collect();
    to_service_json(BatchGetResponse {
        session_id,
        messages,
    })
}

async fn handle_resolve(runtime: &ChannelsRuntime, input: Value) -> Result<Value, HostError> {
    let req: ResolveRequest = serde_json::from_value(input)
        .map_err(|error| HostError::new(WireErrorCode::InvalidInput, error.to_string()))?;
    let Some(platform_message_id) = non_empty_trimmed(Some(req.platform_message_id.as_str()))
    else {
        return Err(HostError::new(
            WireErrorCode::InvalidInput,
            "platformMessageId must not be empty",
        ));
    };

    let has_any_part = req.platform.is_some()
        || req.instance_id.is_some()
        || req.chat_kind.is_some()
        || req.chat_id.is_some();
    let scope = if let Some(raw_umo) = req.umo.as_deref() {
        if has_any_part {
            return Err(HostError::new(
                WireErrorCode::InvalidInput,
                "provide either `umo` or `(platform, instanceId, chatKind, chatId)`, not both",
            ));
        }
        let Some(umo) = non_empty_trimmed(Some(raw_umo)) else {
            return Err(HostError::new(
                WireErrorCode::InvalidInput,
                "umo must not be empty",
            ));
        };
        ResolveScope::Umo(umo)
    } else {
        let (Some(platform), Some(instance_id), Some(chat_kind), Some(chat_id)) = (
            non_empty_trimmed(req.platform.as_deref()),
            non_empty_trimmed(req.instance_id.as_deref()),
            non_empty_trimmed(req.chat_kind.as_deref()),
            non_empty_trimmed(req.chat_id.as_deref()),
        ) else {
            return Err(HostError::new(
                WireErrorCode::InvalidInput,
                "provide either `umo` or all of `platform`, `instanceId`, `chatKind`, and `chatId`",
            ));
        };
        ResolveScope::Parts {
            platform,
            instance_id,
            chat_kind,
            chat_id,
        }
    };

    let bindings = runtime
        .router
        .message_store()
        .resolve_async(ResolveChannelMessageQuery {
            scope,
            platform_message_id,
        })
        .await
        .map_err(map_ext_err)?;
    to_service_json(ResolveResponse {
        matches: bindings
            .into_iter()
            .map(ChannelMessageBindingDto::from)
            .collect(),
    })
}

fn map_ext_err(err: ExtensionError) -> HostError {
    match err {
        ExtensionError::Host(host) => host,
        ExtensionError::InvalidInput { message, .. } | ExtensionError::NotFound(message) => {
            HostError::new(WireErrorCode::InvalidInput, message)
        },
        other => HostError::new(WireErrorCode::DispatchFailed, other.to_string()),
    }
}

fn to_service_json(value: impl Serialize) -> Result<Value, HostError> {
    serde_json::to_value(value)
        .map_err(|error| HostError::new(WireErrorCode::DispatchFailed, error.to_string()))
}
