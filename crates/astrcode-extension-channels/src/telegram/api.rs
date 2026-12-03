//! Telegram Bot HTTP API client, wire responses, and inbound message decoding.

use std::{fmt::Write as _, time::Duration};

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
    ) -> Result<(), TelegramError>;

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

    #[cfg(test)]
    pub(crate) fn with_base_url(api_base: String) -> Self {
        Self {
            api_base: api_base.trim_end_matches('/').to_owned(),
            client: reqwest::Client::new(),
        }
    }

    #[cfg(not(test))]
    fn with_base_url(api_base: String) -> Self {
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
        self.client
            .post(self.method_url(bot_token, method))
            .timeout(Duration::from_secs(request_timeout_secs.max(1)))
            .json(body)
            .send()
            .await?
            .json::<TelegramResponse<T>>()
            .await?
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
        self.post(bot_token, "getUpdates", &body, request_timeout_secs)
            .await
    }

    async fn send_message(
        &self,
        bot_token: &str,
        chat_id: &str,
        text: &str,
        request_timeout_secs: u64,
    ) -> Result<(), TelegramError> {
        let _: serde_json::Value = self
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
        Ok(())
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
    #[error(transparent)]
    Http(#[from] reqwest::Error),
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

pub(crate) fn telegram_bot_fingerprint(bot_token: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bot_token.as_bytes());
    let mut hex = String::with_capacity(digest.as_ref().len() * 2);
    for byte in digest.as_ref() {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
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
        origin: ChannelOrigin::new(
            ChannelPlatform::Telegram,
            "default",
            chat_kind,
            chat_id.clone(),
        ),
        account_scope: account_scope.to_owned(),
        legacy_chat_key: Some(chat_id),
        sender_id,
        message_id: message.message_id.map(|id| id.to_string()),
        self_id: None,
        mentioned_bot,
        text,
    })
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

    let mention_tag = format!("@{username}");
    let first_token = raw_text.split_whitespace().next().unwrap_or("");
    let command_targets_bot = first_token.starts_with('/')
        && first_token
            .split_once('@')
            .is_some_and(|(_, target)| target.eq_ignore_ascii_case(username));
    if command_targets_bot {
        return (true, raw_text.to_owned());
    }

    let mut mentioned = false;
    let mut kept_tokens = Vec::new();
    for token in raw_text.split_whitespace() {
        if token.eq_ignore_ascii_case(&mention_tag) {
            mentioned = true;
            if chat_kind == ChatKind::Group {
                continue;
            }
        }
        kept_tokens.push(token);
    }

    let cleaned = if chat_kind == ChatKind::Group && mentioned {
        kept_tokens.join(" ")
    } else {
        raw_text.to_owned()
    };
    (mentioned, cleaned)
}
