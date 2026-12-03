//! Channel configuration schema, validation, and secret resolution.

use astrcode_extension_sdk::{
    config::{
        apply_optional_string_field, apply_secret_field, apply_string_list_field,
        mutate_object_section, non_empty_trimmed, resolve_secret_value,
    },
    extension::{ExtensionConfig, ExtensionConfigUpdate, ExtensionError},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use url::Url;

use crate::EXTENSION_ID;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ChannelsConfig {
    #[serde(default)]
    pub(crate) telegram: TelegramChannelConfig,
    #[serde(default)]
    pub(crate) qq: QqChannelConfig,
    #[serde(default)]
    pub(crate) qq_official: QqOfficialChannelConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TelegramChannelConfig {
    #[serde(default)]
    pub(crate) enabled: bool,
    #[serde(default)]
    pub(crate) bot_token: Option<String>,
    #[serde(default)]
    pub(crate) bot_token_env: Option<String>,
    #[serde(default)]
    pub(crate) allowed_chat_ids: Vec<String>,
    #[serde(default)]
    pub(crate) allowed_origins: Vec<String>,
    #[serde(default)]
    pub(crate) allow_all_chats: bool,
    #[serde(default = "default_true")]
    pub(crate) group_require_mention: bool,
    #[serde(default)]
    pub(crate) wake_prefixes: Vec<String>,
    #[serde(default)]
    pub(crate) register_commands: bool,
    #[serde(default)]
    pub(crate) streaming: bool,
    #[serde(default = "default_true")]
    pub(crate) send_typing: bool,
    #[serde(default = "default_request_timeout_secs")]
    pub(crate) request_timeout_secs: u64,
    #[serde(default = "default_poll_timeout_secs")]
    pub(crate) poll_timeout_secs: u64,
    #[serde(default = "default_telegram_max_reply_chars")]
    pub(crate) max_reply_chars: usize,
}

impl Default for TelegramChannelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bot_token: None,
            bot_token_env: None,
            allowed_chat_ids: Vec::new(),
            allowed_origins: Vec::new(),
            allow_all_chats: false,
            group_require_mention: true,
            wake_prefixes: Vec::new(),
            register_commands: false,
            streaming: false,
            send_typing: true,
            request_timeout_secs: default_request_timeout_secs(),
            poll_timeout_secs: default_poll_timeout_secs(),
            max_reply_chars: default_telegram_max_reply_chars(),
        }
    }
}

impl TelegramChannelConfig {
    pub(crate) fn active_bot_token(&self) -> Result<Option<String>, ExtensionError> {
        if !self.enabled {
            return Ok(None);
        }
        resolve_bot_token(self).map(|token| (!token.is_empty()).then_some(token))
    }
}

/// WebSocket transport direction for QQ OneBot v11 adapters (NapCat / Lagrange / LLOneBot).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) enum QqTransportMode {
    /// AstrCode listens as a WebSocket server; NapCat/Lagrange connects to it.
    #[default]
    ReverseWs,
    /// AstrCode connects out to a NapCat/Lagrange WebSocket server.
    ForwardWs,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct QqChannelConfig {
    #[serde(default)]
    pub(crate) enabled: bool,
    #[serde(default = "default_instance_id")]
    pub(crate) instance_id: String,
    #[serde(default)]
    pub(crate) mode: QqTransportMode,
    #[serde(default = "default_listen_host")]
    pub(crate) listen_host: String,
    #[serde(default = "default_listen_port")]
    pub(crate) listen_port: u16,
    #[serde(default = "default_ws_path")]
    pub(crate) ws_path: String,
    #[serde(default)]
    pub(crate) ws_url: Option<String>,
    #[serde(default)]
    pub(crate) access_token: Option<String>,
    #[serde(default)]
    pub(crate) access_token_env: Option<String>,
    #[serde(default)]
    pub(crate) allowed_user_ids: Vec<String>,
    #[serde(default)]
    pub(crate) allowed_group_ids: Vec<String>,
    #[serde(default)]
    pub(crate) allowed_origins: Vec<String>,
    #[serde(default)]
    pub(crate) allow_all_private: bool,
    #[serde(default)]
    pub(crate) allow_all_groups: bool,
    #[serde(default = "default_true")]
    pub(crate) group_require_mention: bool,
    #[serde(default)]
    pub(crate) wake_prefixes: Vec<String>,
    #[serde(default = "default_true")]
    pub(crate) reply_with_quote: bool,
    #[serde(default = "default_true")]
    pub(crate) reply_with_at_in_group: bool,
    #[serde(default = "default_request_timeout_secs")]
    pub(crate) action_timeout_secs: u64,
    #[serde(default = "default_reconnect_interval_secs")]
    pub(crate) reconnect_interval_secs: u64,
    #[serde(default = "default_qq_max_reply_chars")]
    pub(crate) max_reply_chars: usize,
    #[serde(default = "default_qq_chunk_delay_ms")]
    pub(crate) chunk_delay_ms: u64,
}

impl Default for QqChannelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            instance_id: default_instance_id(),
            mode: QqTransportMode::default(),
            listen_host: default_listen_host(),
            listen_port: default_listen_port(),
            ws_path: default_ws_path(),
            ws_url: None,
            access_token: None,
            access_token_env: None,
            allowed_user_ids: Vec::new(),
            allowed_group_ids: Vec::new(),
            allowed_origins: Vec::new(),
            allow_all_private: false,
            allow_all_groups: false,
            group_require_mention: true,
            wake_prefixes: Vec::new(),
            reply_with_quote: true,
            reply_with_at_in_group: true,
            action_timeout_secs: default_request_timeout_secs(),
            reconnect_interval_secs: default_reconnect_interval_secs(),
            max_reply_chars: default_qq_max_reply_chars(),
            chunk_delay_ms: default_qq_chunk_delay_ms(),
        }
    }
}

impl QqChannelConfig {
    pub(crate) fn resolve_access_token(&self) -> Result<Option<String>, ExtensionError> {
        let resolved = resolve_optional_secret(
            self.access_token.as_deref(),
            self.access_token_env.as_deref(),
            "qq access token",
        )?;
        Ok((!resolved.is_empty()).then_some(resolved))
    }
}

/// Transport mode for the QQ Official Bot API (`bot.q.qq.com`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) enum QqOfficialTransportMode {
    /// Receive signed HTTP webhook callbacks from QQ Official Platform (recommended).
    #[default]
    Webhook,
    /// Connect outbound to the QQ Official WebSocket Gateway (`/gateway/bot`).
    Websocket,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct QqOfficialChannelConfig {
    #[serde(default)]
    pub(crate) enabled: bool,
    #[serde(default = "default_instance_id")]
    pub(crate) instance_id: String,
    #[serde(default)]
    pub(crate) mode: QqOfficialTransportMode,
    #[serde(default)]
    pub(crate) app_id: Option<String>,
    #[serde(default)]
    pub(crate) app_id_env: Option<String>,
    #[serde(default)]
    pub(crate) client_secret: Option<String>,
    #[serde(default)]
    pub(crate) client_secret_env: Option<String>,
    #[serde(default)]
    pub(crate) sandbox: bool,
    #[serde(default = "default_listen_host")]
    pub(crate) listen_host: String,
    #[serde(default = "default_qq_official_listen_port")]
    pub(crate) listen_port: u16,
    #[serde(default = "default_qq_official_webhook_path")]
    pub(crate) webhook_path: String,
    #[serde(default = "default_true")]
    pub(crate) enable_group_c2c: bool,
    #[serde(default = "default_true")]
    pub(crate) enable_public_guild: bool,
    #[serde(default)]
    pub(crate) enable_private_guild: bool,
    #[serde(default)]
    pub(crate) enable_guild_dm: bool,
    #[serde(default)]
    pub(crate) allowed_user_ids: Vec<String>,
    #[serde(default)]
    pub(crate) allowed_group_ids: Vec<String>,
    #[serde(default)]
    pub(crate) allowed_channel_ids: Vec<String>,
    #[serde(default)]
    pub(crate) allowed_origins: Vec<String>,
    #[serde(default)]
    pub(crate) allow_all_private: bool,
    #[serde(default)]
    pub(crate) allow_all_groups: bool,
    #[serde(default)]
    pub(crate) allow_all_guilds: bool,
    #[serde(default = "default_true")]
    pub(crate) group_require_mention: bool,
    #[serde(default)]
    pub(crate) wake_prefixes: Vec<String>,
    #[serde(default = "default_request_timeout_secs")]
    pub(crate) request_timeout_secs: u64,
    #[serde(default = "default_reconnect_interval_secs")]
    pub(crate) reconnect_interval_secs: u64,
    #[serde(default = "default_qq_official_max_reply_chars")]
    pub(crate) max_reply_chars: usize,
    #[serde(default = "default_qq_chunk_delay_ms")]
    pub(crate) chunk_delay_ms: u64,
}

impl Default for QqOfficialChannelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            instance_id: default_instance_id(),
            mode: QqOfficialTransportMode::default(),
            app_id: None,
            app_id_env: None,
            client_secret: None,
            client_secret_env: None,
            sandbox: false,
            listen_host: default_listen_host(),
            listen_port: default_qq_official_listen_port(),
            webhook_path: default_qq_official_webhook_path(),
            enable_group_c2c: true,
            enable_public_guild: true,
            enable_private_guild: false,
            enable_guild_dm: false,
            allowed_user_ids: Vec::new(),
            allowed_group_ids: Vec::new(),
            allowed_channel_ids: Vec::new(),
            allowed_origins: Vec::new(),
            allow_all_private: false,
            allow_all_groups: false,
            allow_all_guilds: false,
            group_require_mention: true,
            wake_prefixes: Vec::new(),
            request_timeout_secs: default_request_timeout_secs(),
            reconnect_interval_secs: default_reconnect_interval_secs(),
            max_reply_chars: default_qq_official_max_reply_chars(),
            chunk_delay_ms: default_qq_chunk_delay_ms(),
        }
    }
}

impl QqOfficialChannelConfig {
    pub(crate) fn resolve_app_id(&self) -> Result<String, ExtensionError> {
        resolve_required_secret(
            self.app_id.as_deref(),
            self.app_id_env.as_deref(),
            "qqOfficial app_id",
            "qqOfficial.appId or qqOfficial.appIdEnv is required",
        )
    }

    pub(crate) fn resolve_client_secret(&self) -> Result<String, ExtensionError> {
        resolve_required_secret(
            self.client_secret.as_deref(),
            self.client_secret_env.as_deref(),
            "qqOfficial client_secret",
            "qqOfficial.clientSecret or qqOfficial.clientSecretEnv is required",
        )
    }

    pub(crate) const fn intents_bitmask(&self) -> u32 {
        let mut mask = 0u32;
        if self.enable_group_c2c {
            mask |= 1 << 25;
        }
        if self.enable_public_guild {
            mask |= 1 << 30;
        }
        if self.enable_private_guild {
            mask |= 1 << 9;
        }
        if self.enable_guild_dm {
            mask |= 1 << 12;
        }
        mask
    }
}

const fn default_true() -> bool {
    true
}

const fn default_request_timeout_secs() -> u64 {
    30
}

const fn default_poll_timeout_secs() -> u64 {
    25
}

const fn default_telegram_max_reply_chars() -> usize {
    3500
}

fn default_instance_id() -> String {
    "default".to_owned()
}

fn default_listen_host() -> String {
    "127.0.0.1".to_owned()
}

const fn default_listen_port() -> u16 {
    6199
}

fn default_ws_path() -> String {
    "/ws".to_owned()
}

const fn default_reconnect_interval_secs() -> u64 {
    5
}

const fn default_qq_max_reply_chars() -> usize {
    3000
}

const fn default_qq_chunk_delay_ms() -> u64 {
    600
}

const fn default_qq_official_listen_port() -> u16 {
    6196
}

fn default_qq_official_webhook_path() -> String {
    "/qq/webhook".to_owned()
}

const fn default_qq_official_max_reply_chars() -> usize {
    2000
}

pub(crate) fn load_and_validate_config(
    config: &ExtensionConfig,
) -> Result<ChannelsConfig, ExtensionError> {
    let parsed: ChannelsConfig = config.deserialize_or_default()?;
    validate_telegram_config(&parsed.telegram)?;
    validate_qq_config(&parsed.qq)?;
    validate_qq_official_config(&parsed.qq_official)?;
    Ok(parsed)
}

fn validate_telegram_config(cfg: &TelegramChannelConfig) -> Result<(), ExtensionError> {
    if cfg.max_reply_chars == 0 {
        return Err(invalid_channel_config(
            "telegram.maxReplyChars must be greater than zero",
        ));
    }
    if cfg.request_timeout_secs == 0 {
        return Err(invalid_channel_config(
            "telegram.requestTimeoutSecs must be greater than zero",
        ));
    }
    if cfg.poll_timeout_secs == 0 {
        return Err(invalid_channel_config(
            "telegram.pollTimeoutSecs must be greater than zero",
        ));
    }
    Ok(())
}

fn validate_qq_config(cfg: &QqChannelConfig) -> Result<(), ExtensionError> {
    if !is_valid_instance_id(&cfg.instance_id) {
        return Err(invalid_channel_config(
            "qq.instanceId must be non-empty ASCII alphanumeric, '-' or '_'",
        ));
    }
    if !cfg.ws_path.starts_with('/') {
        return Err(invalid_channel_config("qq.wsPath must start with '/'"));
    }
    if cfg.max_reply_chars == 0 {
        return Err(invalid_channel_config(
            "qq.maxReplyChars must be greater than zero",
        ));
    }
    if cfg.action_timeout_secs == 0 {
        return Err(invalid_channel_config(
            "qq.actionTimeoutSecs must be greater than zero",
        ));
    }
    if cfg.reconnect_interval_secs == 0 {
        return Err(invalid_channel_config(
            "qq.reconnectIntervalSecs must be greater than zero",
        ));
    }
    if !cfg.enabled {
        return Ok(());
    }

    match cfg.mode {
        QqTransportMode::ReverseWs => {
            if cfg.listen_host.trim().is_empty() {
                return Err(invalid_channel_config(
                    "qq.listenHost must not be empty in reverseWs mode",
                ));
            }
            if cfg.listen_port == 0 {
                return Err(invalid_channel_config(
                    "qq.listenPort must be greater than zero in reverseWs mode",
                ));
            }
        },
        QqTransportMode::ForwardWs => {
            let raw_url = cfg
                .ws_url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .ok_or_else(|| invalid_channel_config("qq.wsUrl is required in forwardWs mode"))?;
            let parsed = Url::parse(raw_url).map_err(|error| {
                invalid_channel_config(format!("qq.wsUrl is not a valid URL: {error}"))
            })?;
            if !matches!(parsed.scheme(), "ws" | "wss") || parsed.host_str().is_none() {
                return Err(invalid_channel_config(
                    "qq.wsUrl must use ws:// or wss:// and include a host",
                ));
            }
        },
    }
    Ok(())
}

fn validate_qq_official_config(cfg: &QqOfficialChannelConfig) -> Result<(), ExtensionError> {
    if !is_valid_instance_id(&cfg.instance_id) {
        return Err(invalid_channel_config(
            "qqOfficial.instanceId must be non-empty ASCII alphanumeric, '-' or '_'",
        ));
    }
    if !cfg.webhook_path.starts_with('/') {
        return Err(invalid_channel_config(
            "qqOfficial.webhookPath must start with '/'",
        ));
    }
    if cfg.max_reply_chars == 0 {
        return Err(invalid_channel_config(
            "qqOfficial.maxReplyChars must be greater than zero",
        ));
    }
    if cfg.request_timeout_secs == 0 {
        return Err(invalid_channel_config(
            "qqOfficial.requestTimeoutSecs must be greater than zero",
        ));
    }
    if cfg.reconnect_interval_secs == 0 {
        return Err(invalid_channel_config(
            "qqOfficial.reconnectIntervalSecs must be greater than zero",
        ));
    }
    if !cfg.enabled {
        return Ok(());
    }

    if !has_configured_secret(cfg.app_id.as_deref(), cfg.app_id_env.as_deref()) {
        return Err(invalid_channel_config(
            "qqOfficial.appId or qqOfficial.appIdEnv is required when enabled",
        ));
    }
    if !has_configured_secret(
        cfg.client_secret.as_deref(),
        cfg.client_secret_env.as_deref(),
    ) {
        return Err(invalid_channel_config(
            "qqOfficial.clientSecret or qqOfficial.clientSecretEnv is required when enabled",
        ));
    }

    match cfg.mode {
        QqOfficialTransportMode::Webhook => {
            if cfg.listen_host.trim().is_empty() {
                return Err(invalid_channel_config(
                    "qqOfficial.listenHost must not be empty in webhook mode",
                ));
            }
            if cfg.listen_port == 0 {
                return Err(invalid_channel_config(
                    "qqOfficial.listenPort must be greater than zero in webhook mode",
                ));
            }
        },
        QqOfficialTransportMode::Websocket => {
            if cfg.intents_bitmask() == 0 {
                return Err(invalid_channel_config(
                    "qqOfficial requires at least one enabled intent in websocket mode",
                ));
            }
        },
    }
    Ok(())
}

fn has_configured_secret(inline: Option<&str>, env_var: Option<&str>) -> bool {
    let valid_inline = inline.map(str::trim).is_some_and(|value| {
        !value.is_empty()
            && value
                .strip_prefix("env:")
                .is_none_or(|name| !name.trim().is_empty())
    });
    let valid_env = env_var.map(str::trim).is_some_and(|value| {
        !value.is_empty()
            && value
                .strip_prefix("env:")
                .is_none_or(|name| !name.trim().is_empty())
    });
    valid_inline || valid_env
}

fn is_valid_instance_id(instance_id: &str) -> bool {
    !instance_id.is_empty()
        && instance_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn invalid_channel_config(message: impl Into<String>) -> ExtensionError {
    ExtensionError::invalid_input(
        message,
        Some(format!(
            "check [extensions.{EXTENSION_ID}.telegram], [extensions.{EXTENSION_ID}.qq], and \
             [extensions.{EXTENSION_ID}.qqOfficial] in config.toml"
        )),
    )
}

pub(crate) fn resolve_bot_token(cfg: &TelegramChannelConfig) -> Result<String, ExtensionError> {
    resolve_optional_secret(
        cfg.bot_token.as_deref(),
        cfg.bot_token_env.as_deref(),
        "telegram token",
    )
}

fn resolve_required_secret(
    inline: Option<&str>,
    env_var: Option<&str>,
    label: &str,
    missing_message: &str,
) -> Result<String, ExtensionError> {
    let resolved = resolve_optional_secret(inline, env_var, label)?;
    if resolved.trim().is_empty() {
        return Err(ExtensionError::Internal(missing_message.to_owned()));
    }
    Ok(resolved)
}

fn resolve_optional_secret(
    inline: Option<&str>,
    env_var: Option<&str>,
    label: &str,
) -> Result<String, ExtensionError> {
    if let Some(secret) = astrcode_extension_sdk::config::resolve_secret_value(inline, env_var) {
        return Ok(secret);
    }
    if let Some(env_name) = configured_secret_env(inline, env_var) {
        return Err(ExtensionError::Internal(format!(
            "missing {label} environment variable: {env_name}"
        )));
    }
    Ok(String::new())
}

fn configured_secret_env<'a>(inline: Option<&'a str>, env_var: Option<&'a str>) -> Option<&'a str> {
    inline
        .map(str::trim)
        .and_then(|value| value.strip_prefix("env:"))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            env_var
                .map(str::trim)
                .map(|name| name.strip_prefix("env:").map(str::trim).unwrap_or(name))
                .filter(|name| !name.is_empty())
        })
}

// ── Extension Config Web API (view projection & partial patch) ──

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ChannelsConfigView {
    enabled: bool,
    telegram: TelegramChannelConfigView,
    qq: QqChannelConfigView,
    qq_official: QqOfficialChannelConfigView,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TelegramChannelConfigView {
    enabled: bool,
    has_bot_token: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    bot_token_env: Option<String>,
    allowed_chat_ids: Vec<String>,
    allowed_origins: Vec<String>,
    allow_all_chats: bool,
    group_require_mention: bool,
    wake_prefixes: Vec<String>,
    register_commands: bool,
    streaming: bool,
    send_typing: bool,
    request_timeout_secs: u64,
    poll_timeout_secs: u64,
    max_reply_chars: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct QqChannelConfigView {
    enabled: bool,
    instance_id: String,
    mode: QqTransportMode,
    listen_host: String,
    listen_port: u16,
    ws_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    ws_url: Option<String>,
    has_access_token: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    access_token_env: Option<String>,
    allowed_user_ids: Vec<String>,
    allowed_group_ids: Vec<String>,
    allowed_origins: Vec<String>,
    allow_all_private: bool,
    allow_all_groups: bool,
    group_require_mention: bool,
    wake_prefixes: Vec<String>,
    reply_with_quote: bool,
    reply_with_at_in_group: bool,
    action_timeout_secs: u64,
    reconnect_interval_secs: u64,
    max_reply_chars: usize,
    chunk_delay_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct QqOfficialChannelConfigView {
    enabled: bool,
    instance_id: String,
    mode: QqOfficialTransportMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    app_id: Option<String>,
    has_app_id: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    app_id_env: Option<String>,
    has_client_secret: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_secret_env: Option<String>,
    sandbox: bool,
    listen_host: String,
    listen_port: u16,
    webhook_path: String,
    enable_group_c2c: bool,
    enable_public_guild: bool,
    enable_private_guild: bool,
    enable_guild_dm: bool,
    allowed_user_ids: Vec<String>,
    allowed_group_ids: Vec<String>,
    allowed_channel_ids: Vec<String>,
    allowed_origins: Vec<String>,
    allow_all_private: bool,
    allow_all_groups: bool,
    allow_all_guilds: bool,
    group_require_mention: bool,
    wake_prefixes: Vec<String>,
    request_timeout_secs: u64,
    reconnect_interval_secs: u64,
    max_reply_chars: usize,
    chunk_delay_ms: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateChannelsConfigPatch {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    telegram: Option<UpdateTelegramChannelPatch>,
    #[serde(default)]
    qq: Option<UpdateQqChannelPatch>,
    #[serde(default)]
    qq_official: Option<UpdateQqOfficialChannelPatch>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateTelegramChannelPatch {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    bot_token: Option<String>,
    #[serde(default)]
    clear_bot_token: bool,
    #[serde(default)]
    bot_token_env: Option<String>,
    #[serde(default)]
    allowed_chat_ids: Option<Vec<String>>,
    #[serde(default)]
    allowed_origins: Option<Vec<String>>,
    #[serde(default)]
    allow_all_chats: Option<bool>,
    #[serde(default)]
    group_require_mention: Option<bool>,
    #[serde(default)]
    wake_prefixes: Option<Vec<String>>,
    #[serde(default)]
    register_commands: Option<bool>,
    #[serde(default)]
    streaming: Option<bool>,
    #[serde(default)]
    send_typing: Option<bool>,
    #[serde(default)]
    request_timeout_secs: Option<u64>,
    #[serde(default)]
    poll_timeout_secs: Option<u64>,
    #[serde(default)]
    max_reply_chars: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateQqChannelPatch {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    instance_id: Option<String>,
    #[serde(default)]
    mode: Option<QqTransportMode>,
    #[serde(default)]
    listen_host: Option<String>,
    #[serde(default)]
    listen_port: Option<u16>,
    #[serde(default)]
    ws_path: Option<String>,
    #[serde(default)]
    ws_url: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    clear_access_token: bool,
    #[serde(default)]
    access_token_env: Option<String>,
    #[serde(default)]
    allowed_user_ids: Option<Vec<String>>,
    #[serde(default)]
    allowed_group_ids: Option<Vec<String>>,
    #[serde(default)]
    allowed_origins: Option<Vec<String>>,
    #[serde(default)]
    allow_all_private: Option<bool>,
    #[serde(default)]
    allow_all_groups: Option<bool>,
    #[serde(default)]
    group_require_mention: Option<bool>,
    #[serde(default)]
    wake_prefixes: Option<Vec<String>>,
    #[serde(default)]
    reply_with_quote: Option<bool>,
    #[serde(default)]
    reply_with_at_in_group: Option<bool>,
    #[serde(default)]
    action_timeout_secs: Option<u64>,
    #[serde(default)]
    reconnect_interval_secs: Option<u64>,
    #[serde(default)]
    max_reply_chars: Option<usize>,
    #[serde(default)]
    chunk_delay_ms: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateQqOfficialChannelPatch {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    instance_id: Option<String>,
    #[serde(default)]
    mode: Option<QqOfficialTransportMode>,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    app_id_env: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    clear_client_secret: bool,
    #[serde(default)]
    client_secret_env: Option<String>,
    #[serde(default)]
    sandbox: Option<bool>,
    #[serde(default)]
    listen_host: Option<String>,
    #[serde(default)]
    listen_port: Option<u16>,
    #[serde(default)]
    webhook_path: Option<String>,
    #[serde(default)]
    enable_group_c2c: Option<bool>,
    #[serde(default)]
    enable_public_guild: Option<bool>,
    #[serde(default)]
    enable_private_guild: Option<bool>,
    #[serde(default)]
    enable_guild_dm: Option<bool>,
    #[serde(default)]
    allowed_user_ids: Option<Vec<String>>,
    #[serde(default)]
    allowed_group_ids: Option<Vec<String>>,
    #[serde(default)]
    allowed_channel_ids: Option<Vec<String>>,
    #[serde(default)]
    allowed_origins: Option<Vec<String>>,
    #[serde(default)]
    allow_all_private: Option<bool>,
    #[serde(default)]
    allow_all_groups: Option<bool>,
    #[serde(default)]
    allow_all_guilds: Option<bool>,
    #[serde(default)]
    group_require_mention: Option<bool>,
    #[serde(default)]
    wake_prefixes: Option<Vec<String>>,
    #[serde(default)]
    request_timeout_secs: Option<u64>,
    #[serde(default)]
    reconnect_interval_secs: Option<u64>,
    #[serde(default)]
    max_reply_chars: Option<usize>,
    #[serde(default)]
    chunk_delay_ms: Option<u64>,
}

pub(crate) fn config_view(raw: &Value, enabled: bool) -> Value {
    let parsed = if raw.is_null() {
        ChannelsConfig::default()
    } else {
        ChannelsConfig::deserialize(raw).unwrap_or_default()
    };

    let view = ChannelsConfigView {
        enabled,
        telegram: telegram_config_view(&parsed.telegram),
        qq: qq_config_view(&parsed.qq),
        qq_official: qq_official_config_view(&parsed.qq_official),
    };
    serde_json::to_value(view).unwrap_or_else(|_| Value::Object(Map::new()))
}

pub(crate) fn apply_config_update(
    current: &mut Value,
    patch: &Value,
    currently_enabled: bool,
) -> Result<ExtensionConfigUpdate, ExtensionError> {
    let request = UpdateChannelsConfigPatch::deserialize(patch)
        .map_err(|error| invalid_channel_config(error.to_string()))?;

    if request.telegram.is_some() || request.qq.is_some() || request.qq_official.is_some() {
        let mut channels_obj = match std::mem::take(current) {
            Value::Object(map) => map,
            _ => Map::new(),
        };

        if let Some(telegram) = request.telegram {
            mutate_object_section(&mut channels_obj, "telegram", |section| {
                apply_telegram_patch(section, telegram);
            });
        }
        if let Some(qq) = request.qq {
            mutate_object_section(&mut channels_obj, "qq", |section| {
                apply_qq_patch(section, qq)
            })?;
        }
        if let Some(qq_official) = request.qq_official {
            mutate_object_section(&mut channels_obj, "qqOfficial", |section| {
                apply_qq_official_patch(section, qq_official)
            })?;
        }

        *current = Value::Object(channels_obj);
    }

    let effective_enabled = request.enabled.unwrap_or(currently_enabled);
    let any_channel_enabled = current.as_object().is_some_and(|root| {
        ["telegram", "qq", "qqOfficial"].into_iter().any(|key| {
            root.get(key)
                .and_then(|section| section.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
    });
    let warning = (!effective_enabled && any_channel_enabled).then(|| {
        "astrcode-channels extension is currently disabled; set enabled=true to start channel \
         listeners"
            .to_owned()
    });

    Ok(ExtensionConfigUpdate {
        enabled: request.enabled,
        warning,
    })
}

fn telegram_config_view(cfg: &TelegramChannelConfig) -> TelegramChannelConfigView {
    let bot_token_env = non_empty_trimmed(cfg.bot_token_env.as_deref());
    let has_bot_token =
        resolve_secret_value(cfg.bot_token.as_deref(), bot_token_env.as_deref()).is_some();
    TelegramChannelConfigView {
        enabled: cfg.enabled,
        has_bot_token,
        bot_token_env,
        allowed_chat_ids: cfg.allowed_chat_ids.clone(),
        allowed_origins: cfg.allowed_origins.clone(),
        allow_all_chats: cfg.allow_all_chats,
        group_require_mention: cfg.group_require_mention,
        wake_prefixes: cfg.wake_prefixes.clone(),
        register_commands: cfg.register_commands,
        streaming: cfg.streaming,
        send_typing: cfg.send_typing,
        request_timeout_secs: cfg.request_timeout_secs,
        poll_timeout_secs: cfg.poll_timeout_secs,
        max_reply_chars: cfg.max_reply_chars,
    }
}

fn qq_config_view(cfg: &QqChannelConfig) -> QqChannelConfigView {
    let access_token_env = non_empty_trimmed(cfg.access_token_env.as_deref());
    let has_access_token =
        resolve_secret_value(cfg.access_token.as_deref(), access_token_env.as_deref()).is_some();
    QqChannelConfigView {
        enabled: cfg.enabled,
        instance_id: non_empty_or(&cfg.instance_id, default_instance_id),
        mode: cfg.mode,
        listen_host: non_empty_or(&cfg.listen_host, default_listen_host),
        listen_port: cfg.listen_port,
        ws_path: non_empty_or(&cfg.ws_path, default_ws_path),
        ws_url: non_empty_trimmed(cfg.ws_url.as_deref()),
        has_access_token,
        access_token_env,
        allowed_user_ids: cfg.allowed_user_ids.clone(),
        allowed_group_ids: cfg.allowed_group_ids.clone(),
        allowed_origins: cfg.allowed_origins.clone(),
        allow_all_private: cfg.allow_all_private,
        allow_all_groups: cfg.allow_all_groups,
        group_require_mention: cfg.group_require_mention,
        wake_prefixes: cfg.wake_prefixes.clone(),
        reply_with_quote: cfg.reply_with_quote,
        reply_with_at_in_group: cfg.reply_with_at_in_group,
        action_timeout_secs: cfg.action_timeout_secs,
        reconnect_interval_secs: cfg.reconnect_interval_secs,
        max_reply_chars: cfg.max_reply_chars,
        chunk_delay_ms: cfg.chunk_delay_ms,
    }
}

fn qq_official_config_view(cfg: &QqOfficialChannelConfig) -> QqOfficialChannelConfigView {
    let app_id = non_empty_trimmed(cfg.app_id.as_deref());
    let app_id_env = non_empty_trimmed(cfg.app_id_env.as_deref());
    let client_secret_env = non_empty_trimmed(cfg.client_secret_env.as_deref());
    let has_app_id = resolve_secret_value(app_id.as_deref(), app_id_env.as_deref()).is_some();
    let has_client_secret =
        resolve_secret_value(cfg.client_secret.as_deref(), client_secret_env.as_deref()).is_some();
    QqOfficialChannelConfigView {
        enabled: cfg.enabled,
        instance_id: non_empty_or(&cfg.instance_id, default_instance_id),
        mode: cfg.mode,
        app_id,
        has_app_id,
        app_id_env,
        has_client_secret,
        client_secret_env,
        sandbox: cfg.sandbox,
        listen_host: non_empty_or(&cfg.listen_host, default_listen_host),
        listen_port: cfg.listen_port,
        webhook_path: non_empty_or(&cfg.webhook_path, default_qq_official_webhook_path),
        enable_group_c2c: cfg.enable_group_c2c,
        enable_public_guild: cfg.enable_public_guild,
        enable_private_guild: cfg.enable_private_guild,
        enable_guild_dm: cfg.enable_guild_dm,
        allowed_user_ids: cfg.allowed_user_ids.clone(),
        allowed_group_ids: cfg.allowed_group_ids.clone(),
        allowed_channel_ids: cfg.allowed_channel_ids.clone(),
        allowed_origins: cfg.allowed_origins.clone(),
        allow_all_private: cfg.allow_all_private,
        allow_all_groups: cfg.allow_all_groups,
        allow_all_guilds: cfg.allow_all_guilds,
        group_require_mention: cfg.group_require_mention,
        wake_prefixes: cfg.wake_prefixes.clone(),
        request_timeout_secs: cfg.request_timeout_secs,
        reconnect_interval_secs: cfg.reconnect_interval_secs,
        max_reply_chars: cfg.max_reply_chars,
        chunk_delay_ms: cfg.chunk_delay_ms,
    }
}

fn non_empty_or(value: &str, default: fn() -> String) -> String {
    non_empty_trimmed(Some(value)).unwrap_or_else(default)
}

fn apply_telegram_patch(section: &mut Map<String, Value>, req: UpdateTelegramChannelPatch) {
    set_optional_bool(section, "enabled", req.enabled);
    apply_secret_field(
        section,
        "botToken",
        req.bot_token.as_deref(),
        req.clear_bot_token,
    );
    apply_optional_string_field(section, "botTokenEnv", req.bot_token_env.as_deref());
    apply_string_list_field(section, "allowedChatIds", req.allowed_chat_ids);
    apply_string_list_field(section, "allowedOrigins", req.allowed_origins);
    set_optional_bool(section, "allowAllChats", req.allow_all_chats);
    set_optional_bool(section, "groupRequireMention", req.group_require_mention);
    apply_string_list_field(section, "wakePrefixes", req.wake_prefixes);
    set_optional_bool(section, "registerCommands", req.register_commands);
    set_optional_bool(section, "streaming", req.streaming);
    set_optional_bool(section, "sendTyping", req.send_typing);
    set_optional_u64(section, "requestTimeoutSecs", req.request_timeout_secs);
    set_optional_u64(section, "pollTimeoutSecs", req.poll_timeout_secs);
    set_optional_usize(section, "maxReplyChars", req.max_reply_chars);
}

fn apply_qq_patch(
    section: &mut Map<String, Value>,
    req: UpdateQqChannelPatch,
) -> Result<(), ExtensionError> {
    set_optional_bool(section, "enabled", req.enabled);
    set_trimmed_string(section, "instanceId", req.instance_id.as_deref());
    if let Some(mode) = req.mode {
        let serialized = serde_json::to_value(mode)
            .map_err(|error| invalid_channel_config(format!("invalid qq mode: {error}")))?;
        section.insert("mode".to_owned(), serialized);
    }
    set_trimmed_string(section, "listenHost", req.listen_host.as_deref());
    set_optional_u16(section, "listenPort", req.listen_port);
    set_trimmed_string(section, "wsPath", req.ws_path.as_deref());
    apply_optional_string_field(section, "wsUrl", req.ws_url.as_deref());
    apply_secret_field(
        section,
        "accessToken",
        req.access_token.as_deref(),
        req.clear_access_token,
    );
    apply_optional_string_field(section, "accessTokenEnv", req.access_token_env.as_deref());
    apply_string_list_field(section, "allowedUserIds", req.allowed_user_ids);
    apply_string_list_field(section, "allowedGroupIds", req.allowed_group_ids);
    apply_string_list_field(section, "allowedOrigins", req.allowed_origins);
    set_optional_bool(section, "allowAllPrivate", req.allow_all_private);
    set_optional_bool(section, "allowAllGroups", req.allow_all_groups);
    set_optional_bool(section, "groupRequireMention", req.group_require_mention);
    apply_string_list_field(section, "wakePrefixes", req.wake_prefixes);
    set_optional_bool(section, "replyWithQuote", req.reply_with_quote);
    set_optional_bool(section, "replyWithAtInGroup", req.reply_with_at_in_group);
    set_optional_u64(section, "actionTimeoutSecs", req.action_timeout_secs);
    set_optional_u64(
        section,
        "reconnectIntervalSecs",
        req.reconnect_interval_secs,
    );
    set_optional_usize(section, "maxReplyChars", req.max_reply_chars);
    set_optional_u64(section, "chunkDelayMs", req.chunk_delay_ms);
    Ok(())
}

fn apply_qq_official_patch(
    section: &mut Map<String, Value>,
    req: UpdateQqOfficialChannelPatch,
) -> Result<(), ExtensionError> {
    set_optional_bool(section, "enabled", req.enabled);
    set_trimmed_string(section, "instanceId", req.instance_id.as_deref());
    if let Some(mode) = req.mode {
        let serialized = serde_json::to_value(mode)
            .map_err(|error| invalid_channel_config(format!("invalid qqOfficial mode: {error}")))?;
        section.insert("mode".to_owned(), serialized);
    }
    apply_optional_string_field(section, "appId", req.app_id.as_deref());
    apply_optional_string_field(section, "appIdEnv", req.app_id_env.as_deref());
    apply_secret_field(
        section,
        "clientSecret",
        req.client_secret.as_deref(),
        req.clear_client_secret,
    );
    apply_optional_string_field(section, "clientSecretEnv", req.client_secret_env.as_deref());
    set_optional_bool(section, "sandbox", req.sandbox);
    set_trimmed_string(section, "listenHost", req.listen_host.as_deref());
    set_optional_u16(section, "listenPort", req.listen_port);
    set_trimmed_string(section, "webhookPath", req.webhook_path.as_deref());
    set_optional_bool(section, "enableGroupC2c", req.enable_group_c2c);
    set_optional_bool(section, "enablePublicGuild", req.enable_public_guild);
    set_optional_bool(section, "enablePrivateGuild", req.enable_private_guild);
    set_optional_bool(section, "enableGuildDm", req.enable_guild_dm);
    apply_string_list_field(section, "allowedUserIds", req.allowed_user_ids);
    apply_string_list_field(section, "allowedGroupIds", req.allowed_group_ids);
    apply_string_list_field(section, "allowedChannelIds", req.allowed_channel_ids);
    apply_string_list_field(section, "allowedOrigins", req.allowed_origins);
    set_optional_bool(section, "allowAllPrivate", req.allow_all_private);
    set_optional_bool(section, "allowAllGroups", req.allow_all_groups);
    set_optional_bool(section, "allowAllGuilds", req.allow_all_guilds);
    set_optional_bool(section, "groupRequireMention", req.group_require_mention);
    apply_string_list_field(section, "wakePrefixes", req.wake_prefixes);
    set_optional_u64(section, "requestTimeoutSecs", req.request_timeout_secs);
    set_optional_u64(
        section,
        "reconnectIntervalSecs",
        req.reconnect_interval_secs,
    );
    set_optional_usize(section, "maxReplyChars", req.max_reply_chars);
    set_optional_u64(section, "chunkDelayMs", req.chunk_delay_ms);
    Ok(())
}

fn set_optional_bool(map: &mut Map<String, Value>, key: &str, value: Option<bool>) {
    if let Some(flag) = value {
        map.insert(key.to_owned(), Value::Bool(flag));
    }
}

fn set_optional_u64(map: &mut Map<String, Value>, key: &str, value: Option<u64>) {
    if let Some(num) = value {
        map.insert(key.to_owned(), serde_json::json!(num));
    }
}

fn set_optional_u16(map: &mut Map<String, Value>, key: &str, value: Option<u16>) {
    if let Some(num) = value {
        map.insert(key.to_owned(), serde_json::json!(num));
    }
}

fn set_optional_usize(map: &mut Map<String, Value>, key: &str, value: Option<usize>) {
    if let Some(num) = value {
        map.insert(key.to_owned(), serde_json::json!(num));
    }
}

fn set_trimmed_string(map: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    if let Some(raw) = value {
        map.insert(key.to_owned(), Value::String(raw.trim().to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn config_view_redacts_secrets_and_fills_defaults() {
        let raw = json!({
            "telegram": { "enabled": true, "botToken": "tg-secret" },
            "qqOfficial": { "appId": "1020001", "clientSecret": "qq-secret" }
        });
        let view = config_view(&raw, false);
        assert_eq!(view["enabled"], false);
        assert_eq!(view["telegram"]["hasBotToken"], true);
        assert!(view["telegram"].get("botToken").is_none());
        assert_eq!(view["qq"]["mode"], "reverseWs");
        assert_eq!(view["qqOfficial"]["appId"], "1020001");
        assert_eq!(view["qqOfficial"]["hasAppId"], true);
        assert_eq!(view["qqOfficial"]["hasClientSecret"], true);
        assert!(view["qqOfficial"].get("clientSecret").is_none());
    }

    #[test]
    fn apply_config_update_supports_partial_merge_dedup_clear_and_disabled_warning() {
        let mut raw = Value::Null;
        let update = apply_config_update(
            &mut raw,
            &json!({
                "qqOfficial": {
                    "enabled": true,
                    "appId": "102000123",
                    "clientSecret": "secret-1",
                    "allowedUserIds": [" u1 ", "u1", ""]
                }
            }),
            false,
        )
        .unwrap();
        assert_eq!(update.enabled, None);
        assert!(
            update
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("disabled"))
        );
        assert_eq!(raw["qqOfficial"]["allowedUserIds"], json!(["u1"]));
        assert_eq!(raw["qqOfficial"]["clientSecret"], "secret-1");

        // Partial update of qq preserves qqOfficial secret.
        let update = apply_config_update(
            &mut raw,
            &json!({
                "enabled": true,
                "qq": { "accessToken": "qq-token" }
            }),
            false,
        )
        .unwrap();
        assert_eq!(update.enabled, Some(true));
        assert!(update.warning.is_none());
        assert_eq!(raw["qqOfficial"]["clientSecret"], "secret-1");
        assert_eq!(raw["qq"]["accessToken"], "qq-token");

        // Clearing secret removes the stored key.
        apply_config_update(
            &mut raw,
            &json!({
                "qqOfficial": { "enabled": false, "clearClientSecret": true }
            }),
            true,
        )
        .unwrap();
        assert!(raw["qqOfficial"].get("clientSecret").is_none());
    }

    #[test]
    fn apply_config_update_rejects_invalid_transport_mode() {
        let mut raw = Value::Null;
        let err = apply_config_update(&mut raw, &json!({ "qq": { "mode": "bogus" } }), false)
            .unwrap_err();
        assert!(matches!(err, ExtensionError::InvalidInput { .. }));
    }
}
