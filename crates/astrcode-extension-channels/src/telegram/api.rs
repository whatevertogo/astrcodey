//! Telegram Bot HTTP API client, wire responses, and inbound message decoding.

use std::time::Duration;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;

use crate::origin::{ChannelOrigin, ChannelPlatform, ChatKind, InboundEnvelope};

const TELEGRAM_API_BASE: &str = "https://api.telegram.org";

#[async_trait::async_trait]
pub(crate) trait TelegramApi: Send + Sync {
    async fn get_updates(
        &self,
        bot_token: &str,
        offset: Option<i64>,
        timeout_secs: u64,
        request_timeout_secs: u64,
    ) -> Result<Vec<TelegramUpdate>, TelegramError>;

    async fn send_message(
        &self,
        bot_token: &str,
        chat_id: &str,
        text: &str,
        request_timeout_secs: u64,
    ) -> Result<Option<String>, TelegramError>;

    async fn set_commands(
        &self,
        bot_token: &str,
        commands: Vec<TelegramBotCommand>,
        request_timeout_secs: u64,
    ) -> Result<(), TelegramError>;

    async fn send_chat_action(
        &self,
        _bot_token: &str,
        _chat_id: &str,
        _action: &str,
        _request_timeout_secs: u64,
    ) -> Result<(), TelegramError> {
        Ok(())
    }

    async fn get_me(
        &self,
        _bot_token: &str,
        _request_timeout_secs: u64,
    ) -> Result<Option<String>, TelegramError> {
        Ok(None)
    }
}

pub(crate) struct HttpTelegramApi {
    api_base: String,
    client: reqwest::Client,
}

impl HttpTelegramApi {
    pub(crate) fn new() -> Self {
        Self::with_base_url(TELEGRAM_API_BASE.to_owned())
    }

    pub(crate) fn with_base_url(api_base: String) -> Self {
        Self {
            api_base: api_base.trim_end_matches('/').to_owned(),
            client: reqwest::Client::new(),
        }
    }

    fn method_url(&self, bot_token: &str, method: &str) -> String {
        format!("{}/bot{bot_token}/{method}", self.api_base)
    }

    async fn post<T: DeserializeOwned>(
        &self,
        bot_token: &str,
        method: &str,
        body: &impl Serialize,
        request_timeout_secs: u64,
    ) -> Result<T, TelegramError> {
        let scrub = |error: reqwest::Error| {
            let msg = error.without_url().to_string();
            TelegramError::Http(crate::status::sanitize_secret(&msg, bot_token))
        };
        self.client
            .post(self.method_url(bot_token, method))
            .timeout(Duration::from_secs(request_timeout_secs.max(1)))
            .json(body)
            .send()
            .await
            .map_err(&scrub)?
            .json::<TelegramResponse<T>>()
            .await
            .map_err(&scrub)?
            .into_result()
    }
}

#[async_trait::async_trait]
impl TelegramApi for HttpTelegramApi {
    async fn get_updates(
        &self,
        bot_token: &str,
        offset: Option<i64>,
        timeout_secs: u64,
        request_timeout_secs: u64,
    ) -> Result<Vec<TelegramUpdate>, TelegramError> {
        let mut body = json!({
            "timeout": timeout_secs,
            "allowed_updates": ["message"],
        });
        if let Some(offset) = offset {
            body["offset"] = json!(offset);
        }
        let effective_timeout = request_timeout_secs.max(timeout_secs.saturating_add(5));
        self.post(bot_token, "getUpdates", &body, effective_timeout)
            .await
    }

    async fn send_message(
        &self,
        bot_token: &str,
        chat_id: &str,
        text: &str,
        request_timeout_secs: u64,
    ) -> Result<Option<String>, TelegramError> {
        let response: serde_json::Value = self
            .post(
                bot_token,
                "sendMessage",
                &json!({
                    "chat_id": chat_id,
                    "text": text,
                }),
                request_timeout_secs,
            )
            .await?;
        Ok(extract_telegram_message_id(&response))
    }

    async fn set_commands(
        &self,
        bot_token: &str,
        commands: Vec<TelegramBotCommand>,
        request_timeout_secs: u64,
    ) -> Result<(), TelegramError> {
        let _: bool = self
            .post(
                bot_token,
                "setMyCommands",
                &json!({ "commands": commands }),
                request_timeout_secs,
            )
            .await?;
        Ok(())
    }

    async fn send_chat_action(
        &self,
        bot_token: &str,
        chat_id: &str,
        action: &str,
        request_timeout_secs: u64,
    ) -> Result<(), TelegramError> {
        let _: bool = self
            .post(
                bot_token,
                "sendChatAction",
                &json!({
                    "chat_id": chat_id,
                    "action": action,
                }),
                request_timeout_secs,
            )
            .await?;
        Ok(())
    }

    async fn get_me(
        &self,
        bot_token: &str,
        request_timeout_secs: u64,
    ) -> Result<Option<String>, TelegramError> {
        let user: TelegramUser = self
            .post(bot_token, "getMe", &json!({}), request_timeout_secs)
            .await?;
        Ok(user.username)
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum TelegramError {
    #[error("{0}")]
    Http(String),
    #[error("{0}")]
    Api(String),
}

#[derive(Debug, Deserialize)]
struct TelegramResponse<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
}

impl<T> TelegramResponse<T> {
    fn into_result(self) -> Result<T, TelegramError> {
        if self.ok {
            self.result
                .ok_or_else(|| TelegramError::Api("telegram response missing result".into()))
        } else {
            Err(TelegramError::Api(
                self.description
                    .unwrap_or_else(|| "telegram api error".into()),
            ))
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TelegramUpdate {
    pub(crate) update_id: i64,
    message: Option<TelegramMessage>,
}

#[derive(Debug, Clone, Deserialize)]
struct TelegramMessage {
    #[serde(default)]
    message_id: Option<i64>,
    #[serde(default)]
    from: Option<TelegramUser>,
    chat: TelegramChat,
    text: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct TelegramChat {
    id: i64,
    #[serde(rename = "type", default)]
    chat_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct TelegramUser {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    username: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct TelegramBotCommand {
    pub(crate) command: &'static str,
    pub(crate) description: &'static str,
}

pub(crate) fn extract_telegram_message_id(response: &serde_json::Value) -> Option<String> {
    match response.get("message_id")? {
        serde_json::Value::Number(num) => Some(num.to_string()),
        serde_json::Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        },
        _ => None,
    }
}

pub(crate) fn telegram_bot_fingerprint(bot_token: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bot_token.as_bytes());
    astrcode_extension_sdk::types::encode_lower_hex(digest.as_ref())
}

pub(crate) fn inbound_message(
    update: TelegramUpdate,
    bot_username: Option<&str>,
    account_scope: &str,
) -> Option<InboundEnvelope> {
    let message = update.message?;
    let raw_text = message.text?.trim().to_owned();
    if raw_text.is_empty() {
        return None;
    }

    let chat_id = message.chat.id.to_string();
    let chat_kind = match message.chat.chat_type.as_deref() {
        Some("group" | "supergroup" | "channel") => ChatKind::Group,
        _ => ChatKind::Direct,
    };
    let sender_id = message
        .from
        .and_then(|user| user.id)
        .map(|id| id.to_string())
        .unwrap_or_else(|| chat_id.clone());

    let (mentioned_bot, text) = extract_bot_mention(&raw_text, chat_kind, bot_username);
    if text.is_empty() {
        return None;
    }

    Some(InboundEnvelope {
        origin: ChannelOrigin::new(ChannelPlatform::Telegram, "default", chat_kind, chat_id),
        account_scope: account_scope.to_owned(),
        sender_id,
        message_id: message.message_id.map(|id| id.to_string()),
        self_id: None,
        mentioned_bot,
        text,
    })
}

fn is_username_boundary(ch: char) -> bool {
    !(ch.is_ascii_alphanumeric() || ch == '_')
}

fn extract_bot_mention(
    raw_text: &str,
    chat_kind: ChatKind,
    bot_username: Option<&str>,
) -> (bool, String) {
    let Some(username) = bot_username
        .map(str::trim)
        .map(|name| name.trim_start_matches('@'))
        .filter(|name| !name.is_empty())
    else {
        return (false, raw_text.to_owned());
    };

    let first_token = raw_text.split_whitespace().next().unwrap_or("");
    let command_targets_bot = first_token.starts_with('/')
        && first_token
            .split_once('@')
            .is_some_and(|(_, target)| target.eq_ignore_ascii_case(username));
    if command_targets_bot {
        return (true, raw_text.to_owned());
    }

    let mut mentioned = false;
    let mut out = String::with_capacity(raw_text.len());
    let mut rest = raw_text;

    while let Some(at_idx) = rest.find('@') {
        let before = &rest[..at_idx];
        let prev_char = before
            .chars()
            .next_back()
            .or_else(|| out.chars().next_back());
        let after_at = &rest[at_idx + 1..];
        let matched = prev_char.is_none_or(|ch| is_username_boundary(ch) && ch != '.')
            && after_at.len() >= username.len()
            && after_at.is_char_boundary(username.len())
            && after_at[..username.len()].eq_ignore_ascii_case(username)
            && after_at[username.len()..]
                .chars()
                .next()
                .is_none_or(is_username_boundary);

        if matched {
            mentioned = true;
            if chat_kind == ChatKind::Group {
                out.push_str(before);
                let mut next = &after_at[username.len()..];
                if out.is_empty() || out.ends_with(['\n', '\r']) {
                    next = next.trim_start_matches([' ', '\t']);
                    if out.is_empty() {
                        next = next
                            .strip_prefix("\r\n")
                            .or_else(|| next.strip_prefix('\n'))
                            .unwrap_or(next);
                    }
                } else if out.ends_with([' ', '\t']) {
                    next = next.trim_start_matches([' ', '\t']);
                }
                rest = next;
                continue;
            }
        }

        out.push_str(before);
        out.push('@');
        rest = after_at;
    }

    if !rest.is_empty() {
        out.push_str(rest);
    }

    let cleaned = if chat_kind == ChatKind::Group && mentioned {
        out.trim_end().to_owned()
    } else {
        raw_text.to_owned()
    };
    (mentioned, cleaned)
}

#[cfg(test)]
mod tests {
    use super::extract_bot_mention;
    use crate::origin::ChatKind;

    #[test]
    fn extract_bot_mention_preserves_newlines_indentation_and_punctuation() {
        let (mentioned, text) = extract_bot_mention(
            "@AstrBot check this:\n    fn main() {\n        println!(\"hi\");\n    }",
            ChatKind::Group,
            Some("astrbot"),
        );
        assert!(mentioned);
        assert_eq!(
            text,
            "check this:\n    fn main() {\n        println!(\"hi\");\n    }"
        );

        let (mentioned, text) = extract_bot_mention(
            "@AstrBot\n    indented_line_1\n        indented_line_2",
            ChatKind::Group,
            Some("astrbot"),
        );
        assert!(mentioned);
        assert_eq!(text, "    indented_line_1\n        indented_line_2");

        let (mentioned, text) =
            extract_bot_mention("@AstrBot, please review", ChatKind::Group, Some("astrbot"));
        assert!(mentioned);
        assert_eq!(text, ", please review");

        // Must not match email addresses or longer usernames.
        let (mentioned, text) = extract_bot_mention(
            "contact user@astrbot.example or @astrbot_dev",
            ChatKind::Group,
            Some("astrbot"),
        );
        assert!(!mentioned);
        assert_eq!(text, "contact user@astrbot.example or @astrbot_dev");
    }
}
