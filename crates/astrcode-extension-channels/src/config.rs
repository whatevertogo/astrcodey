//! Channel configuration schema, validation, and secret resolution.

use astrcode_extension_sdk::{
    config::{
        apply_optional_string_field, apply_secret_pair, apply_string_list_field,
        apply_trimmed_string_field, merge_serializable_patch, mutate_object_section,
        non_empty_trimmed, redact_secret_in_object, resolve_secret_value, take_object_map,
    },
    extension::{ExtensionConfig, ExtensionConfigUpdate, ExtensionError},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use url::Url;

use crate::{EXTENSION_ID, status::sanitize_url_for_display};

const DEFAULT_INSTANCE_ID: &str = "default";
const DEFAULT_LISTEN_HOST: &str = "127.0.0.1";
const DEFAULT_WS_PATH: &str = "/ws";
const DEFAULT_QQ_OFFICIAL_WEBHOOK_PATH: &str = "/qq/webhook";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ChannelsConfig {
    /// Platform-qualified identities recognized as the agent's owner (e.g. `"telegram:12345"`,
    /// `"qq:67890"`). Only direct chats matching `ownerIdentities` gain `owner` memory access.
    pub(crate) owner_identities: Vec<String>,
    pub(crate) telegram: TelegramChannelConfig,
    pub(crate) qq: QqChannelConfig,
    pub(crate) qq_official: QqOfficialChannelConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TelegramChannelConfig {
    pub(crate) enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bot_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bot_token_env: Option<String>,
    pub(crate) allowed_chat_ids: Vec<String>,
    pub(crate) allowed_origins: Vec<String>,
    pub(crate) allow_all_chats: bool,
    pub(crate) group_require_mention: bool,
    pub(crate) wake_prefixes: Vec<String>,
    pub(crate) register_commands: bool,
    pub(crate) streaming: bool,
    pub(crate) send_typing: bool,
    pub(crate) request_timeout_secs: u64,
    pub(crate) poll_timeout_secs: u64,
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
            request_timeout_secs: 30,
            poll_timeout_secs: 25,
            max_reply_chars: 3500,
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
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct QqChannelConfig {
    pub(crate) enabled: bool,
    pub(crate) instance_id: String,
    pub(crate) mode: QqTransportMode,
    pub(crate) listen_host: String,
    pub(crate) listen_port: u16,
    pub(crate) ws_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ws_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) access_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) access_token_env: Option<String>,
    pub(crate) allowed_user_ids: Vec<String>,
    pub(crate) allowed_group_ids: Vec<String>,
    pub(crate) allowed_origins: Vec<String>,
    pub(crate) allow_all_private: bool,
    pub(crate) allow_all_groups: bool,
    pub(crate) group_require_mention: bool,
    pub(crate) wake_prefixes: Vec<String>,
    pub(crate) reply_with_quote: bool,
    pub(crate) reply_with_at_in_group: bool,
    pub(crate) action_timeout_secs: u64,
    pub(crate) reconnect_interval_secs: u64,
    pub(crate) max_reply_chars: usize,
    pub(crate) chunk_delay_ms: u64,
}

impl Default for QqChannelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            instance_id: DEFAULT_INSTANCE_ID.to_owned(),
            mode: QqTransportMode::default(),
            listen_host: DEFAULT_LISTEN_HOST.to_owned(),
            listen_port: 6199,
            ws_path: DEFAULT_WS_PATH.to_owned(),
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
            action_timeout_secs: 30,
            reconnect_interval_secs: 5,
            max_reply_chars: 3000,
            chunk_delay_ms: 600,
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
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct QqOfficialChannelConfig {
    pub(crate) enabled: bool,
    pub(crate) instance_id: String,
    pub(crate) mode: QqOfficialTransportMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) app_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) app_id_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) client_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) client_secret_env: Option<String>,
    pub(crate) sandbox: bool,
    pub(crate) listen_host: String,
    pub(crate) listen_port: u16,
    pub(crate) webhook_path: String,
    pub(crate) enable_group_c2c: bool,
    pub(crate) enable_public_guild: bool,
    pub(crate) enable_private_guild: bool,
    pub(crate) enable_guild_dm: bool,
    pub(crate) allowed_user_ids: Vec<String>,
    pub(crate) allowed_group_ids: Vec<String>,
    pub(crate) allowed_channel_ids: Vec<String>,
    pub(crate) allowed_origins: Vec<String>,
    pub(crate) allow_all_private: bool,
    pub(crate) allow_all_groups: bool,
    pub(crate) allow_all_guilds: bool,
    pub(crate) group_require_mention: bool,
    pub(crate) wake_prefixes: Vec<String>,
    pub(crate) request_timeout_secs: u64,
    pub(crate) reconnect_interval_secs: u64,
    pub(crate) max_reply_chars: usize,
    pub(crate) chunk_delay_ms: u64,
}

impl Default for QqOfficialChannelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            instance_id: DEFAULT_INSTANCE_ID.to_owned(),
            mode: QqOfficialTransportMode::default(),
            app_id: None,
            app_id_env: None,
            client_secret: None,
            client_secret_env: None,
            sandbox: false,
            listen_host: DEFAULT_LISTEN_HOST.to_owned(),
            listen_port: 6196,
            webhook_path: DEFAULT_QQ_OFFICIAL_WEBHOOK_PATH.to_owned(),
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
            request_timeout_secs: 30,
            reconnect_interval_secs: 5,
            max_reply_chars: 2000,
            chunk_delay_ms: 600,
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

fn validate_common_qq_fields(
    prefix: &str,
    instance_id: &str,
    (path_field, path): (&str, &str),
    max_reply_chars: usize,
    (timeout_field, timeout_secs): (&str, u64),
    reconnect_interval_secs: u64,
) -> Result<(), ExtensionError> {
    if !is_valid_instance_id(instance_id) {
        return Err(invalid_channel_config(format!(
            "{prefix}.instanceId must be non-empty ASCII alphanumeric, '-' or '_'"
        )));
    }
    if !path.starts_with('/') {
        return Err(invalid_channel_config(format!(
            "{prefix}.{path_field} must start with '/'"
        )));
    }
    if max_reply_chars == 0 {
        return Err(invalid_channel_config(format!(
            "{prefix}.maxReplyChars must be greater than zero"
        )));
    }
    if timeout_secs == 0 {
        return Err(invalid_channel_config(format!(
            "{prefix}.{timeout_field} must be greater than zero"
        )));
    }
    if reconnect_interval_secs == 0 {
        return Err(invalid_channel_config(format!(
            "{prefix}.reconnectIntervalSecs must be greater than zero"
        )));
    }
    Ok(())
}

fn validate_listener_addr(
    prefix: &str,
    mode_label: &str,
    host: &str,
    port: u16,
) -> Result<(), ExtensionError> {
    if host.trim().is_empty() {
        return Err(invalid_channel_config(format!(
            "{prefix}.listenHost must not be empty in {mode_label} mode"
        )));
    }
    if port == 0 {
        return Err(invalid_channel_config(format!(
            "{prefix}.listenPort must be greater than zero in {mode_label} mode"
        )));
    }
    Ok(())
}

fn validate_qq_config(cfg: &QqChannelConfig) -> Result<(), ExtensionError> {
    validate_common_qq_fields(
        "qq",
        &cfg.instance_id,
        ("wsPath", &cfg.ws_path),
        cfg.max_reply_chars,
        ("actionTimeoutSecs", cfg.action_timeout_secs),
        cfg.reconnect_interval_secs,
    )?;
    if !cfg.enabled {
        return Ok(());
    }

    match cfg.mode {
        QqTransportMode::ReverseWs => {
            validate_listener_addr("qq", "reverseWs", &cfg.listen_host, cfg.listen_port)?;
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
    validate_common_qq_fields(
        "qqOfficial",
        &cfg.instance_id,
        ("webhookPath", &cfg.webhook_path),
        cfg.max_reply_chars,
        ("requestTimeoutSecs", cfg.request_timeout_secs),
        cfg.reconnect_interval_secs,
    )?;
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
            validate_listener_addr("qqOfficial", "webhook", &cfg.listen_host, cfg.listen_port)?;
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
    [inline, env_var].into_iter().any(|raw| {
        raw.map(str::trim).is_some_and(|value| {
            !value.is_empty()
                && value
                    .strip_prefix("env:")
                    .is_none_or(|name| !name.trim().is_empty())
        })
    })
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

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct UpdateChannelsConfigPatch {
    enabled: Option<bool>,
    owner_identities: Option<Vec<String>>,
    telegram: Option<UpdateTelegramChannelPatch>,
    qq: Option<UpdateQqChannelPatch>,
    qq_official: Option<UpdateQqOfficialChannelPatch>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct UpdateTelegramChannelPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(skip_serializing)]
    bot_token: Option<String>,
    #[serde(skip_serializing)]
    clear_bot_token: bool,
    #[serde(skip_serializing)]
    bot_token_env: Option<String>,
    #[serde(skip_serializing)]
    allowed_chat_ids: Option<Vec<String>>,
    #[serde(skip_serializing)]
    allowed_origins: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_all_chats: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    group_require_mention: Option<bool>,
    #[serde(skip_serializing)]
    wake_prefixes: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    register_commands: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    streaming: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    send_typing: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    poll_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_reply_chars: Option<usize>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct UpdateQqChannelPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(skip_serializing)]
    instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<QqTransportMode>,
    #[serde(skip_serializing)]
    listen_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    listen_port: Option<u16>,
    #[serde(skip_serializing)]
    ws_path: Option<String>,
    #[serde(skip_serializing)]
    ws_url: Option<String>,
    #[serde(skip_serializing)]
    access_token: Option<String>,
    #[serde(skip_serializing)]
    clear_access_token: bool,
    #[serde(skip_serializing)]
    access_token_env: Option<String>,
    #[serde(skip_serializing)]
    allowed_user_ids: Option<Vec<String>>,
    #[serde(skip_serializing)]
    allowed_group_ids: Option<Vec<String>>,
    #[serde(skip_serializing)]
    allowed_origins: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_all_private: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_all_groups: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    group_require_mention: Option<bool>,
    #[serde(skip_serializing)]
    wake_prefixes: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_with_quote: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_with_at_in_group: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    action_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reconnect_interval_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_reply_chars: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chunk_delay_ms: Option<u64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct UpdateQqOfficialChannelPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(skip_serializing)]
    instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<QqOfficialTransportMode>,
    #[serde(skip_serializing)]
    app_id: Option<String>,
    #[serde(skip_serializing)]
    app_id_env: Option<String>,
    #[serde(skip_serializing)]
    client_secret: Option<String>,
    #[serde(skip_serializing)]
    clear_client_secret: bool,
    #[serde(skip_serializing)]
    client_secret_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sandbox: Option<bool>,
    #[serde(skip_serializing)]
    listen_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    listen_port: Option<u16>,
    #[serde(skip_serializing)]
    webhook_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enable_group_c2c: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enable_public_guild: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enable_private_guild: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enable_guild_dm: Option<bool>,
    #[serde(skip_serializing)]
    allowed_user_ids: Option<Vec<String>>,
    #[serde(skip_serializing)]
    allowed_group_ids: Option<Vec<String>>,
    #[serde(skip_serializing)]
    allowed_channel_ids: Option<Vec<String>>,
    #[serde(skip_serializing)]
    allowed_origins: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_all_private: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_all_groups: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_all_guilds: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    group_require_mention: Option<bool>,
    #[serde(skip_serializing)]
    wake_prefixes: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reconnect_interval_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_reply_chars: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chunk_delay_ms: Option<u64>,
}

fn recover_channels_config_for_view(raw: &Value) -> (ChannelsConfig, Option<String>) {
    if raw.is_null() {
        return (ChannelsConfig::default(), None);
    }
    match ChannelsConfig::deserialize(raw) {
        Ok(parsed) => (parsed, None),
        Err(error) => {
            tracing::warn!(
                extension_id = EXTENSION_ID,
                error = %error,
                "channels config failed validation while building config view; recovering valid sections"
            );
            let mut recovered = ChannelsConfig::default();
            if let Some(obj) = raw.as_object() {
                if let Some(owners) = obj.get("ownerIdentities")
                    && let Ok(list) = Vec::<String>::deserialize(owners)
                {
                    recovered.owner_identities = list;
                }
                if let Some(section) = obj.get("telegram") {
                    match TelegramChannelConfig::deserialize(section) {
                        Ok(cfg) => recovered.telegram = cfg,
                        Err(sec_err) => tracing::warn!(
                            extension_id = EXTENSION_ID,
                            section = "telegram",
                            error = %sec_err,
                            "telegram config section invalid in config view"
                        ),
                    }
                }
                if let Some(section) = obj.get("qq") {
                    match QqChannelConfig::deserialize(section) {
                        Ok(cfg) => recovered.qq = cfg,
                        Err(sec_err) => tracing::warn!(
                            extension_id = EXTENSION_ID,
                            section = "qq",
                            error = %sec_err,
                            "qq config section invalid in config view"
                        ),
                    }
                }
                if let Some(section) = obj.get("qqOfficial") {
                    match QqOfficialChannelConfig::deserialize(section) {
                        Ok(cfg) => recovered.qq_official = cfg,
                        Err(sec_err) => tracing::warn!(
                            extension_id = EXTENSION_ID,
                            section = "qqOfficial",
                            error = %sec_err,
                            "qqOfficial config section invalid in config view"
                        ),
                    }
                }
            }
            (recovered, Some(error.to_string()))
        },
    }
}

pub(crate) fn config_view(raw: &Value, enabled: bool) -> Value {
    let (mut parsed, config_error) = recover_channels_config_for_view(raw);
    parsed.qq.instance_id = non_empty_or(&parsed.qq.instance_id, DEFAULT_INSTANCE_ID);
    parsed.qq.listen_host = non_empty_or(&parsed.qq.listen_host, DEFAULT_LISTEN_HOST);
    parsed.qq.ws_path = non_empty_or(&parsed.qq.ws_path, DEFAULT_WS_PATH);
    parsed.qq.ws_url =
        non_empty_trimmed(parsed.qq.ws_url.as_deref()).map(|url| sanitize_url_for_display(&url));

    parsed.qq_official.instance_id =
        non_empty_or(&parsed.qq_official.instance_id, DEFAULT_INSTANCE_ID);
    parsed.qq_official.listen_host =
        non_empty_or(&parsed.qq_official.listen_host, DEFAULT_LISTEN_HOST);
    parsed.qq_official.webhook_path = non_empty_or(
        &parsed.qq_official.webhook_path,
        DEFAULT_QQ_OFFICIAL_WEBHOOK_PATH,
    );
    parsed.qq_official.app_id = non_empty_trimmed(parsed.qq_official.app_id.as_deref());
    parsed.qq_official.app_id_env = non_empty_trimmed(parsed.qq_official.app_id_env.as_deref());

    let mut root = match serde_json::to_value(&parsed) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    root.insert("enabled".to_owned(), Value::Bool(enabled));
    if let Some(error) = config_error {
        root.insert("configError".to_owned(), Value::String(error));
    }

    if let Some(Value::Object(telegram)) = root.get_mut("telegram") {
        redact_secret_in_object(telegram, "botToken", "botTokenEnv", "hasBotToken", None);
    }
    if let Some(Value::Object(qq)) = root.get_mut("qq") {
        redact_secret_in_object(qq, "accessToken", "accessTokenEnv", "hasAccessToken", None);
    }
    if let Some(Value::Object(qq_official)) = root.get_mut("qqOfficial") {
        let has_app_id = resolve_secret_value(
            parsed.qq_official.app_id.as_deref(),
            parsed.qq_official.app_id_env.as_deref(),
        )
        .is_some();
        qq_official.insert("hasAppId".to_owned(), Value::Bool(has_app_id));
        redact_secret_in_object(
            qq_official,
            "clientSecret",
            "clientSecretEnv",
            "hasClientSecret",
            None,
        );
    }
    Value::Object(root)
}

pub(crate) fn apply_config_update(
    current: &mut Value,
    patch: &Value,
    currently_enabled: bool,
) -> Result<ExtensionConfigUpdate, ExtensionError> {
    let request = UpdateChannelsConfigPatch::deserialize(patch)
        .map_err(|error| invalid_channel_config(error.to_string()))?;

    if request.owner_identities.is_some()
        || request.telegram.is_some()
        || request.qq.is_some()
        || request.qq_official.is_some()
    {
        let mut candidate = current.clone();
        let mut channels_obj = take_object_map(&mut candidate);

        apply_string_list_field(
            &mut channels_obj,
            "ownerIdentities",
            request.owner_identities,
        );
        if let Some(telegram) = request.telegram {
            mutate_object_section(&mut channels_obj, "telegram", |section| {
                apply_telegram_patch(section, telegram)
            })?;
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

        let next_value = Value::Object(channels_obj);
        let parsed = ChannelsConfig::deserialize(&next_value)
            .map_err(|error| invalid_channel_config(error.to_string()))?;
        validate_telegram_config(&parsed.telegram)?;
        validate_qq_config(&parsed.qq)?;
        validate_qq_official_config(&parsed.qq_official)?;
        *current = next_value;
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

fn non_empty_or(value: &str, default: &str) -> String {
    non_empty_trimmed(Some(value)).unwrap_or_else(|| default.to_owned())
}

fn apply_telegram_patch(
    section: &mut Map<String, Value>,
    req: UpdateTelegramChannelPatch,
) -> Result<(), ExtensionError> {
    merge_serializable_patch(section, &req)
        .map_err(|error| invalid_channel_config(error.to_string()))?;
    apply_secret_pair(
        section,
        "botToken",
        "botTokenEnv",
        req.bot_token.as_deref(),
        req.clear_bot_token,
        req.bot_token_env.as_deref(),
    );
    apply_string_list_field(section, "allowedChatIds", req.allowed_chat_ids);
    apply_string_list_field(section, "allowedOrigins", req.allowed_origins);
    apply_string_list_field(section, "wakePrefixes", req.wake_prefixes);
    Ok(())
}

fn apply_qq_patch(
    section: &mut Map<String, Value>,
    req: UpdateQqChannelPatch,
) -> Result<(), ExtensionError> {
    merge_serializable_patch(section, &req)
        .map_err(|error| invalid_channel_config(error.to_string()))?;
    apply_trimmed_string_field(section, "instanceId", req.instance_id.as_deref());
    apply_trimmed_string_field(section, "listenHost", req.listen_host.as_deref());
    apply_trimmed_string_field(section, "wsPath", req.ws_path.as_deref());
    let preserve_redacted_ws_url = req.ws_url.as_deref().is_some_and(|incoming| {
        let trimmed = incoming.trim();
        !trimmed.is_empty()
            && section
                .get("wsUrl")
                .and_then(Value::as_str)
                .is_some_and(|existing| sanitize_url_for_display(existing) == trimmed)
    });
    if !preserve_redacted_ws_url {
        apply_optional_string_field(section, "wsUrl", req.ws_url.as_deref());
    }
    apply_secret_pair(
        section,
        "accessToken",
        "accessTokenEnv",
        req.access_token.as_deref(),
        req.clear_access_token,
        req.access_token_env.as_deref(),
    );
    apply_string_list_field(section, "allowedUserIds", req.allowed_user_ids);
    apply_string_list_field(section, "allowedGroupIds", req.allowed_group_ids);
    apply_string_list_field(section, "allowedOrigins", req.allowed_origins);
    apply_string_list_field(section, "wakePrefixes", req.wake_prefixes);
    Ok(())
}

fn apply_qq_official_patch(
    section: &mut Map<String, Value>,
    req: UpdateQqOfficialChannelPatch,
) -> Result<(), ExtensionError> {
    merge_serializable_patch(section, &req)
        .map_err(|error| invalid_channel_config(error.to_string()))?;
    apply_trimmed_string_field(section, "instanceId", req.instance_id.as_deref());
    apply_optional_string_field(section, "appId", req.app_id.as_deref());
    apply_optional_string_field(section, "appIdEnv", req.app_id_env.as_deref());
    apply_secret_pair(
        section,
        "clientSecret",
        "clientSecretEnv",
        req.client_secret.as_deref(),
        req.clear_client_secret,
        req.client_secret_env.as_deref(),
    );
    apply_trimmed_string_field(section, "listenHost", req.listen_host.as_deref());
    apply_trimmed_string_field(section, "webhookPath", req.webhook_path.as_deref());
    apply_string_list_field(section, "allowedUserIds", req.allowed_user_ids);
    apply_string_list_field(section, "allowedGroupIds", req.allowed_group_ids);
    apply_string_list_field(section, "allowedChannelIds", req.allowed_channel_ids);
    apply_string_list_field(section, "allowedOrigins", req.allowed_origins);
    apply_string_list_field(section, "wakePrefixes", req.wake_prefixes);
    Ok(())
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

    #[test]
    fn config_view_reports_corruption_preserves_valid_sections_and_scrubs_ws_url() {
        let raw = json!({
            "telegram": { "enabled": true, "botToken": "tg-secret" },
            "qq": {
                "mode": "forwardWs",
                "wsUrl": "ws://user:pass@127.0.0.1:3001/ws?access_token=tok123",
                "unknownCorruptField": 42
            },
            "qqOfficial": { "appId": "1020001", "clientSecret": "qq-secret" }
        });
        let view = config_view(&raw, true);
        assert!(
            view.get("configError").and_then(Value::as_str).is_some(),
            "corrupt config must surface configError instead of silently defaulting"
        );
        // Valid sibling sections must survive recovery.
        assert_eq!(view["telegram"]["enabled"], true);
        assert_eq!(view["telegram"]["hasBotToken"], true);
        assert_eq!(view["qqOfficial"]["appId"], "1020001");

        // Valid config with secret query param in wsUrl scrubs it in view and preserves on
        // unchanged save.
        let mut clean = json!({
            "qq": {
                "enabled": false,
                "mode": "forwardWs",
                "wsUrl": "ws://user:pass@127.0.0.1:3001/ws?access_token=tok123"
            }
        });
        let clean_view = config_view(&clean, true);
        assert!(clean_view.get("configError").is_none());
        let displayed = clean_view["qq"]["wsUrl"].as_str().unwrap();
        assert!(
            !displayed.contains("tok123"),
            "wsUrl token leaked: {displayed}"
        );
        assert!(
            !displayed.contains("pass"),
            "wsUrl password leaked: {displayed}"
        );

        apply_config_update(
            &mut clean,
            &json!({ "qq": { "wsUrl": displayed, "chunkDelayMs": 800 } }),
            true,
        )
        .unwrap();
        assert_eq!(
            clean["qq"]["wsUrl"],
            "ws://user:pass@127.0.0.1:3001/ws?access_token=tok123"
        );
        assert_eq!(clean["qq"]["chunkDelayMs"], 800);
    }
}
