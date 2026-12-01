//! OneBot v11 wire decoding and outbound message action builders for QQ.

use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use crate::{
    config::QqChannelConfig,
    origin::{ChannelOrigin, ChannelPlatform, ChatKind, InboundEnvelope, ReplyTarget},
};

const QQ_BUTLER_USER_ID: &str = "2854196310";

#[derive(Debug, thiserror::Error)]
pub(crate) enum OneBotError {
    #[error("invalid onebot json frame: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid qq target id `{0}`")]
    InvalidTarget(String),
    #[error("onebot action failed (retcode={retcode}): {message}")]
    ActionFailed { retcode: i64, message: String },
    #[error("no active qq onebot websocket connection")]
    NotConnected,
    #[error("qq onebot websocket disconnected while waiting for action response")]
    Disconnected,
    #[error("qq onebot action timed out")]
    Timeout,
    #[error("qq onebot websocket channel is shutting down")]
    Cancelled,
    #[error("qq onebot websocket send failed: {0}")]
    SendFailed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OneBotActionResponse {
    pub(crate) status: String,
    pub(crate) retcode: i64,
    pub(crate) echo: String,
    pub(crate) message: Option<String>,
    pub(crate) wording: Option<String>,
}

impl OneBotActionResponse {
    pub(crate) fn into_result(self) -> Result<(), OneBotError> {
        let ok_status = self.status == "ok" || self.status == "async";
        let ok_retcode = self.retcode == 0 || self.retcode == 1;
        if ok_status && ok_retcode {
            return Ok(());
        }
        let message = self
            .wording
            .filter(|text| !text.is_empty())
            .or_else(|| self.message.filter(|text| !text.is_empty()))
            .unwrap_or_else(|| format!("status={}", self.status));
        Err(OneBotError::ActionFailed {
            retcode: self.retcode,
            message,
        })
    }
}

#[derive(Debug, Deserialize)]
struct WireOneBotActionResponse {
    #[serde(default)]
    status: String,
    #[serde(default)]
    retcode: i64,
    echo: String,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    wording: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct OneBotSender {
    #[serde(default, deserialize_with = "deserialize_optional_onebot_id")]
    pub(crate) user_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct OneBotMessageEvent {
    #[serde(deserialize_with = "deserialize_onebot_id")]
    pub(crate) self_id: String,
    pub(crate) message_type: String,
    #[serde(default, deserialize_with = "deserialize_optional_onebot_id")]
    pub(crate) user_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_onebot_id")]
    pub(crate) group_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_onebot_id")]
    pub(crate) message_id: Option<String>,
    #[serde(default)]
    pub(crate) sender: Option<OneBotSender>,
    #[serde(default)]
    pub(crate) message: Value,
    #[serde(default)]
    pub(crate) raw_message: Option<String>,
}

#[derive(Debug)]
pub(crate) enum OneBotFrame {
    Message(OneBotMessageEvent),
    LifecycleOrHeartbeat { self_id: Option<String> },
    ActionResponse(OneBotActionResponse),
    Ignored,
}

pub(crate) fn parse_frame(raw_text: &str) -> Result<OneBotFrame, OneBotError> {
    let value: Value = serde_json::from_str(raw_text)?;
    if let Some(post_type) = value.get("post_type").and_then(Value::as_str) {
        return match post_type {
            "message" => Ok(OneBotFrame::Message(serde_json::from_value(value)?)),
            "meta_event" => Ok(OneBotFrame::LifecycleOrHeartbeat {
                self_id: value_as_id(value.get("self_id")),
            }),
            _ => Ok(OneBotFrame::Ignored),
        };
    }
    if value.get("echo").and_then(Value::as_str).is_some() {
        let resp: WireOneBotActionResponse = serde_json::from_value(value)?;
        return Ok(OneBotFrame::ActionResponse(OneBotActionResponse {
            status: resp.status,
            retcode: resp.retcode,
            echo: resp.echo,
            message: resp.message,
            wording: resp.wording,
        }));
    }
    Ok(OneBotFrame::Ignored)
}

pub(crate) fn decode_inbound(
    event: OneBotMessageEvent,
    instance_id: &str,
) -> Option<InboundEnvelope> {
    let sender_id = event
        .user_id
        .or_else(|| event.sender.and_then(|sender| sender.user_id))?;
    if sender_id == QQ_BUTLER_USER_ID || sender_id == event.self_id {
        return None;
    }

    let (chat_kind, chat_id) = match event.message_type.as_str() {
        "private" => (ChatKind::Direct, sender_id.clone()),
        "group" => (ChatKind::Group, event.group_id?),
        _ => return None,
    };

    let (mentioned_bot, text) = match &event.message {
        Value::Array(segments) => parse_array_segments(segments, &event.self_id),
        Value::String(cq_text) => parse_cq_message(cq_text, &event.self_id),
        _ => event
            .raw_message
            .as_deref()
            .map(|raw| parse_cq_message(raw, &event.self_id))
            .unwrap_or_default(),
    };

    let trimmed = text.trim().to_owned();
    if trimmed.is_empty() {
        return None;
    }

    Some(InboundEnvelope {
        origin: ChannelOrigin::new(ChannelPlatform::Qq, instance_id, chat_kind, chat_id),
        account_scope: format!("qq:{instance_id}:{}", event.self_id),
        legacy_chat_key: None,
        sender_id,
        message_id: event.message_id,
        self_id: Some(event.self_id),
        mentioned_bot,
        text: trimmed,
    })
}

pub(crate) fn build_send_action(
    target: &ReplyTarget,
    text: &str,
    chunk_index: usize,
    cfg: &QqChannelConfig,
    echo: &str,
) -> Result<Value, OneBotError> {
    let target_id = target
        .origin
        .chat_id
        .parse::<i64>()
        .map_err(|_| OneBotError::InvalidTarget(target.origin.chat_id.clone()))?;

    let mut segments = Vec::new();
    if chunk_index == 0 {
        if cfg.reply_with_quote
            && let Some(message_id) = target
                .reply_to_message_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
        {
            segments.push(json!({
                "type": "reply",
                "data": { "id": message_id },
            }));
        }
        if target.origin.chat_kind == ChatKind::Group
            && cfg.reply_with_at_in_group
            && let Some(sender_id) = target
                .sender_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
        {
            segments.push(json!({
                "type": "at",
                "data": { "qq": sender_id },
            }));
            segments.push(json!({
                "type": "text",
                "data": { "text": " " },
            }));
        }
    }
    segments.push(json!({
        "type": "text",
        "data": { "text": text },
    }));

    Ok(match target.origin.chat_kind {
        ChatKind::Group => json!({
            "action": "send_group_msg",
            "params": {
                "group_id": target_id,
                "message": segments,
            },
            "echo": echo,
        }),
        ChatKind::Direct => json!({
            "action": "send_private_msg",
            "params": {
                "user_id": target_id,
                "message": segments,
            },
            "echo": echo,
        }),
        ChatKind::GuildChannel | ChatKind::GuildDirect => {
            return Err(OneBotError::InvalidTarget(target.origin.umo()));
        },
    })
}

fn parse_array_segments(segments: &[Value], self_id: &str) -> (bool, String) {
    let mut out = String::new();
    let mut mentioned_bot = false;
    let mut stripped_first_self_at = false;

    for segment in segments {
        let Some(kind) = segment.get("type").and_then(Value::as_str) else {
            continue;
        };
        let Some(data) = segment.get("data") else {
            continue;
        };
        match kind {
            "text" => {
                if let Some(text) = data.get("text").and_then(Value::as_str) {
                    out.push_str(text);
                }
            },
            "markdown" => {
                if let Some(text) = data
                    .get("markdown")
                    .or_else(|| data.get("content"))
                    .and_then(Value::as_str)
                {
                    out.push_str(text);
                }
            },
            "at" => {
                if let Some(qq) = value_as_id(data.get("qq")) {
                    push_at_mention(
                        &mut out,
                        &qq,
                        self_id,
                        &mut mentioned_bot,
                        &mut stripped_first_self_at,
                    );
                }
            },
            _ => {},
        }
    }
    (mentioned_bot, out)
}

fn parse_cq_message(raw: &str, self_id: &str) -> (bool, String) {
    let mut out = String::new();
    let mut mentioned_bot = false;
    let mut stripped_first_self_at = false;
    let mut rest = raw;

    while let Some(start) = rest.find("[CQ:") {
        out.push_str(&unescape_cq(&rest[..start]));
        let after_prefix = &rest[start + 4..];
        let Some(end) = after_prefix.find(']') else {
            out.push_str(&unescape_cq(&rest[start..]));
            rest = "";
            break;
        };
        let tag = &after_prefix[..end];
        if let Some(qq) = parse_cq_at_target(tag) {
            push_at_mention(
                &mut out,
                &qq,
                self_id,
                &mut mentioned_bot,
                &mut stripped_first_self_at,
            );
        }
        rest = &after_prefix[end + 1..];
    }
    if !rest.is_empty() {
        out.push_str(&unescape_cq(rest));
    }
    (mentioned_bot, out)
}

fn push_at_mention(
    out: &mut String,
    qq: &str,
    self_id: &str,
    mentioned_bot: &mut bool,
    stripped_first_self_at: &mut bool,
) {
    if qq == self_id {
        *mentioned_bot = true;
        if !*stripped_first_self_at {
            *stripped_first_self_at = true;
            return;
        }
    }
    if qq == "all" {
        out.push_str("@all ");
    } else {
        out.push('@');
        out.push_str(qq);
        out.push(' ');
    }
}

fn parse_cq_at_target(tag: &str) -> Option<String> {
    let mut parts = tag.split(',');
    let kind = parts.next()?;
    if kind != "at" {
        return None;
    }
    for param in parts {
        if let Some((key, value)) = param.split_once('=')
            && key.trim() == "qq"
        {
            return Some(unescape_cq(value.trim()));
        }
    }
    None
}

fn unescape_cq(text: &str) -> String {
    text.replace("&#91;", "[")
        .replace("&#93;", "]")
        .replace("&#44;", ",")
        .replace("&amp;", "&")
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneBotIdRepr {
    String(String),
    Signed(i64),
    Unsigned(u64),
}

impl OneBotIdRepr {
    fn into_string(self) -> String {
        match self {
            Self::String(value) => value,
            Self::Signed(value) => value.to_string(),
            Self::Unsigned(value) => value.to_string(),
        }
    }
}

fn deserialize_onebot_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    OneBotIdRepr::deserialize(deserializer).map(OneBotIdRepr::into_string)
}

fn deserialize_optional_onebot_id<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<OneBotIdRepr>::deserialize(deserializer).map(|opt| opt.map(OneBotIdRepr::into_string))
}

fn value_as_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}
