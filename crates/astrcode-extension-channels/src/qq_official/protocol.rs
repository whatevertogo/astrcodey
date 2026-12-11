//! QQ Official Bot OpenAPI v2 / Gateway / Webhook wire protocol and message normalization.

use serde::Deserialize;
use serde_json::{Value, json};

use crate::origin::{ChannelOrigin, ChannelPlatform, ChatKind, InboundEnvelope, ReplyTarget};

pub(crate) const OP_DISPATCH: u8 = 0;
pub(crate) const OP_HEARTBEAT: u8 = 1;
pub(crate) const OP_IDENTIFY: u8 = 2;
pub(crate) const OP_RESUME: u8 = 6;
pub(crate) const OP_RECONNECT: u8 = 7;
pub(crate) const OP_INVALID_SESSION: u8 = 9;
pub(crate) const OP_HELLO: u8 = 10;
pub(crate) const OP_HEARTBEAT_ACK: u8 = 11;
pub(crate) const OP_HTTP_CALLBACK_ACK: u8 = 12;
pub(crate) const OP_CALLBACK_VALIDATION: u8 = 13;

#[derive(Debug, thiserror::Error)]
pub(crate) enum QqOfficialError {
    #[error("qq official http error: {0}")]
    Http(String),
    #[error("qq official json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("qq official api error (status={status}, code={code:?}): {message}")]
    Api {
        status: u16,
        code: Option<i64>,
        message: String,
    },
    #[error("qq official auth error: {0}")]
    Auth(String),
    #[error("qq official crypto error: {0}")]
    Crypto(String),
    #[error("invalid qq official target `{0}`")]
    InvalidTarget(String),
    #[error("qq official gateway error: {0}")]
    Gateway(String),
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct QqOfficialPayload {
    pub(crate) op: u8,
    #[serde(default)]
    pub(crate) d: Value,
    #[serde(default)]
    pub(crate) s: Option<u64>,
    #[serde(default)]
    pub(crate) t: Option<String>,
    #[serde(default)]
    pub(crate) id: Option<String>,
}

pub(crate) fn decode_dispatch_event(
    event_type: &str,
    data: &Value,
    instance_id: &str,
    app_id: &str,
    known_bot_id: Option<&str>,
) -> Option<InboundEnvelope> {
    match event_type {
        "C2C_MESSAGE_CREATE" => decode_c2c_event(data, instance_id, app_id, known_bot_id),
        "GROUP_AT_MESSAGE_CREATE" => {
            decode_group_event(data, instance_id, app_id, known_bot_id, true)
        },
        "GROUP_MESSAGE_CREATE" => {
            decode_group_event(data, instance_id, app_id, known_bot_id, false)
        },
        "AT_MESSAGE_CREATE" => decode_guild_event(data, instance_id, app_id, known_bot_id, true),
        "MESSAGE_CREATE" => decode_guild_event(data, instance_id, app_id, known_bot_id, false),
        "DIRECT_MESSAGE_CREATE" => decode_guild_dm_event(data, instance_id, app_id, known_bot_id),
        _ => None,
    }
}

struct EnvelopeInput<'a> {
    data: &'a Value,
    instance_id: &'a str,
    app_id: &'a str,
    chat_kind: ChatKind,
    chat_id: &'a str,
    sender_id: &'a str,
    self_id: Option<String>,
    mentioned_bot: bool,
    text: &'a str,
}

fn build_envelope(input: EnvelopeInput<'_>) -> InboundEnvelope {
    InboundEnvelope {
        origin: ChannelOrigin::new(
            ChannelPlatform::QqOfficial,
            input.instance_id,
            input.chat_kind,
            input.chat_id.to_owned(),
        ),
        account_scope: account_scope(input.instance_id, input.app_id),
        legacy_chat_key: None,
        sender_id: input.sender_id.to_owned(),
        message_id: non_empty_str(input.data.get("id")).map(str::to_owned),
        self_id: input.self_id,
        mentioned_bot: input.mentioned_bot,
        text: input.text.to_owned(),
    }
}

fn decode_c2c_event(
    data: &Value,
    instance_id: &str,
    app_id: &str,
    known_bot_id: Option<&str>,
) -> Option<InboundEnvelope> {
    if data.pointer("/author/bot").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let sender_id = non_empty_str(
        data.pointer("/author/user_openid")
            .or_else(|| data.pointer("/author/id")),
    )?;
    if known_bot_id.is_some_and(|bot_id| bot_id == sender_id) {
        return None;
    }
    let text = data.get("content").and_then(Value::as_str)?.trim();
    if text.is_empty() {
        return None;
    }

    Some(build_envelope(EnvelopeInput {
        data,
        instance_id,
        app_id,
        chat_kind: ChatKind::Direct,
        chat_id: sender_id,
        sender_id,
        self_id: known_bot_id.map(str::to_owned),
        mentioned_bot: false,
        text,
    }))
}

fn decode_group_event(
    data: &Value,
    instance_id: &str,
    app_id: &str,
    known_bot_id: Option<&str>,
    is_at_event: bool,
) -> Option<InboundEnvelope> {
    if data.pointer("/author/bot").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let group_openid = non_empty_str(data.get("group_openid"))?;
    let sender_id = non_empty_str(
        data.pointer("/author/member_openid")
            .or_else(|| data.pointer("/author/id")),
    )?;
    if known_bot_id.is_some_and(|bot_id| bot_id == sender_id) {
        return None;
    }
    let raw_content = data.get("content").and_then(Value::as_str)?;

    let mut bot_ids = collect_group_bot_mention_ids(data.get("mentions"));
    if let Some(bot_id) = known_bot_id.filter(|id| !id.is_empty())
        && !bot_ids.iter().any(|existing| existing == bot_id)
    {
        bot_ids.push(bot_id.to_owned());
    }

    let strip_leading_any_at = is_at_event && bot_ids.is_empty();
    let (matched_tag, cleaned) = strip_mention_tags(raw_content, &bot_ids, strip_leading_any_at);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mentioned_bot = is_at_event || has_is_you_mention(data.get("mentions")) || matched_tag;
    let self_id = bot_ids
        .into_iter()
        .next()
        .or_else(|| known_bot_id.map(str::to_owned));

    Some(build_envelope(EnvelopeInput {
        data,
        instance_id,
        app_id,
        chat_kind: ChatKind::Group,
        chat_id: group_openid,
        sender_id,
        self_id,
        mentioned_bot,
        text: trimmed,
    }))
}

fn decode_guild_event(
    data: &Value,
    instance_id: &str,
    app_id: &str,
    known_bot_id: Option<&str>,
    is_at_event: bool,
) -> Option<InboundEnvelope> {
    if data.pointer("/author/bot").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let channel_id = non_empty_str(data.get("channel_id"))?;
    let sender_id = non_empty_str(data.pointer("/author/id"))?;
    let raw_content = data.get("content").and_then(Value::as_str)?;

    let mut bot_ids = collect_guild_bot_mention_ids(data.get("mentions"), known_bot_id);
    if is_at_event
        && bot_ids.is_empty()
        && let Some(first_id) = first_mention_id(data.get("mentions"))
    {
        bot_ids.push(first_id);
    }

    let (matched_tag, cleaned) =
        strip_mention_tags(raw_content, &bot_ids, is_at_event && bot_ids.is_empty());
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mentioned_bot = is_at_event || !bot_ids.is_empty() || matched_tag;
    let self_id = bot_ids
        .into_iter()
        .next()
        .or_else(|| known_bot_id.map(str::to_owned));

    Some(build_envelope(EnvelopeInput {
        data,
        instance_id,
        app_id,
        chat_kind: ChatKind::GuildChannel,
        chat_id: channel_id,
        sender_id,
        self_id,
        mentioned_bot,
        text: trimmed,
    }))
}

fn decode_guild_dm_event(
    data: &Value,
    instance_id: &str,
    app_id: &str,
    known_bot_id: Option<&str>,
) -> Option<InboundEnvelope> {
    if data.pointer("/author/bot").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let guild_id = non_empty_str(data.get("guild_id"))?;
    let sender_id = non_empty_str(data.pointer("/author/id"))?;
    let text = data.get("content").and_then(Value::as_str)?.trim();
    if text.is_empty() {
        return None;
    }

    Some(build_envelope(EnvelopeInput {
        data,
        instance_id,
        app_id,
        chat_kind: ChatKind::GuildDirect,
        chat_id: guild_id,
        sender_id,
        self_id: known_bot_id.map(str::to_owned),
        mentioned_bot: false,
        text,
    }))
}

pub(crate) fn build_send_request(
    target: &ReplyTarget,
    text: &str,
    chunk_index: usize,
) -> Result<(String, Value), QqOfficialError> {
    let chat_id = target.origin.chat_id.trim();
    if !is_safe_path_segment(chat_id) {
        return Err(QqOfficialError::InvalidTarget(target.origin.umo()));
    }

    let msg_seq = u32::try_from(chunk_index)
        .unwrap_or(u32::MAX - 1)
        .saturating_add(1);
    let reply_msg_id = target
        .reply_to_message_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());

    let (path, mut body) = match target.origin.chat_kind {
        ChatKind::Direct => (
            format!("/v2/users/{chat_id}/messages"),
            json!({
                "content": text,
                "msg_type": 0,
                "msg_seq": msg_seq,
            }),
        ),
        ChatKind::Group => (
            format!("/v2/groups/{chat_id}/messages"),
            json!({
                "content": text,
                "msg_type": 0,
                "msg_seq": msg_seq,
            }),
        ),
        ChatKind::GuildChannel => (
            format!("/channels/{chat_id}/messages"),
            json!({ "content": text }),
        ),
        ChatKind::GuildDirect => (
            format!("/dms/{chat_id}/messages"),
            json!({ "content": text }),
        ),
    };
    if let Some(msg_id) = reply_msg_id {
        body["msg_id"] = Value::String(msg_id.to_owned());
    }
    Ok((path, body))
}

fn account_scope(instance_id: &str, app_id: &str) -> String {
    format!("qq_official:{instance_id}:{app_id}")
}

fn is_safe_path_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && !segment.contains(['/', '\\', '?', '#', '%'])
        && !segment.contains("..")
        && !segment
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn has_is_you_mention(mentions: Option<&Value>) -> bool {
    mentions.and_then(Value::as_array).is_some_and(|items| {
        items
            .iter()
            .any(|item| item.get("is_you").and_then(Value::as_bool) == Some(true))
    })
}

fn collect_group_bot_mention_ids(mentions: Option<&Value>) -> Vec<String> {
    mentions
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.get("is_you").and_then(Value::as_bool) == Some(true))
                .filter_map(|item| non_empty_str(item.get("id")).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn collect_guild_bot_mention_ids(
    mentions: Option<&Value>,
    known_bot_id: Option<&str>,
) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(items) = mentions.and_then(Value::as_array) {
        for item in items {
            let Some(id) = non_empty_str(item.get("id")) else {
                continue;
            };
            let is_bot = item.get("bot").and_then(Value::as_bool) == Some(true)
                || known_bot_id.is_some_and(|bot_id| bot_id == id);
            if is_bot && !ids.iter().any(|existing| existing == id) {
                ids.push(id.to_owned());
            }
        }
    }
    if let Some(bot_id) = known_bot_id.filter(|id| !id.is_empty())
        && !ids.iter().any(|existing| existing == bot_id)
    {
        ids.push(bot_id.to_owned());
    }
    ids
}

fn first_mention_id(mentions: Option<&Value>) -> Option<String> {
    mentions
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| non_empty_str(item.get("id")))
        .map(str::to_owned)
}

fn strip_mention_tags(
    content: &str,
    bot_ids: &[String],
    strip_leading_any_at: bool,
) -> (bool, String) {
    let mut out = String::with_capacity(content.len());
    let mut matched = false;
    let mut rest = content;

    while let Some(lt_idx) = rest.find('<') {
        out.push_str(&rest[..lt_idx]);
        let candidate = &rest[lt_idx..];
        if let Some((tag_end, target_id)) = parse_mention_tag(candidate) {
            let at_start = out.trim().is_empty();
            let is_bot = bot_ids.iter().any(|id| id == target_id);
            if is_bot || (strip_leading_any_at && at_start) {
                if is_bot {
                    matched = true;
                }
                rest = &candidate[tag_end..];
                if out.is_empty() || out.ends_with([' ', '\t', '\n', '\r']) {
                    rest = rest.trim_start_matches([' ', '\t']);
                }
                continue;
            }
        }
        out.push('<');
        rest = &candidate[1..];
    }

    if !rest.is_empty() {
        out.push_str(rest);
    }
    (matched, out)
}

fn parse_mention_tag(input: &str) -> Option<(usize, &str)> {
    let gt_idx = input.find('>')?;
    let inside = &input[1..gt_idx];
    if inside.contains('<') {
        return None;
    }
    if let Some(raw_id) = inside
        .strip_prefix("@!")
        .or_else(|| inside.strip_prefix('@'))
    {
        let id = raw_id.trim();
        return (!id.is_empty() && !id.chars().any(char::is_whitespace))
            .then_some((gt_idx + 1, id));
    }
    if let Some(attrs) = inside.strip_prefix("qqbot-at-user")
        && attrs.starts_with(char::is_whitespace)
        && let Some(id_start) = attrs.find("id=\"")
    {
        let value = &attrs[id_start + 4..];
        let id_end = value.find('"')?;
        let id = value[..id_end].trim();
        return (!id.is_empty()).then_some((gt_idx + 1, id));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::is_safe_path_segment;

    #[test]
    fn is_safe_path_segment_rejects_percent_dots_and_control_chars() {
        assert!(is_safe_path_segment("group-open_123.abc"));
        assert!(!is_safe_path_segment(""));
        assert!(!is_safe_path_segment("."));
        assert!(!is_safe_path_segment(".."));
        assert!(!is_safe_path_segment("a%2fb"));
        assert!(!is_safe_path_segment("%2e%2e"));
        assert!(!is_safe_path_segment("bad\x00id"));
        assert!(!is_safe_path_segment("bad\r\nid"));
    }
}
