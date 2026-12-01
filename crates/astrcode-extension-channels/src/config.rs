//! Channel configuration schema, validation, and secret resolution.

use astrcode_extension_sdk::extension::{ExtensionConfig, ExtensionError};
use serde::{Deserialize, Serialize};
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
