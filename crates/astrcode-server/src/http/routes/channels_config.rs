//! 消息通道（`extensions.astrcode-channels`）配置读取与更新路由。

use std::collections::{BTreeMap, HashSet};

use astrcode_core::config::Config;
use astrcode_extension_sdk::config::resolve_secret_value;
use astrcode_protocol::{
    events::ClientNotification,
    http::{
        ChannelsConfigViewDto, QqChannelConfigViewDto, QqOfficialChannelConfigViewDto,
        TelegramChannelConfigViewDto, UpdateChannelsConfigRequest, UpdateChannelsConfigResponseDto,
        UpdateQqChannelConfigRequest, UpdateQqOfficialChannelConfigRequest,
        UpdateTelegramChannelConfigRequest,
    },
    wire::{QqOfficialTransportModeDto, QqTransportModeDto},
};
use axum::{
    Json,
    extract::State,
    response::{IntoResponse, Response},
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use super::{ConfigRequestError, update_config};
use crate::http::HttpState;

pub(in crate::http) const CHANNELS_EXTENSION_ID: &str = "astrcode-channels";

const DEFAULT_INSTANCE_ID: &str = "default";
const DEFAULT_LISTEN_HOST: &str = "127.0.0.1";
const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 30;
const DEFAULT_RECONNECT_INTERVAL_SECS: u64 = 5;

const DEFAULT_TELEGRAM_POLL_TIMEOUT_SECS: u64 = 25;
const DEFAULT_TELEGRAM_MAX_REPLY_CHARS: usize = 3500;

const DEFAULT_QQ_LISTEN_PORT: u16 = 6199;
const DEFAULT_QQ_WS_PATH: &str = "/ws";
const DEFAULT_QQ_MAX_REPLY_CHARS: usize = 3000;
const DEFAULT_QQ_CHUNK_DELAY_MS: u64 = 600;

const DEFAULT_QQ_OFFICIAL_LISTEN_PORT: u16 = 6196;
const DEFAULT_QQ_OFFICIAL_WEBHOOK_PATH: &str = "/qq/webhook";
const DEFAULT_QQ_OFFICIAL_MAX_REPLY_CHARS: usize = 2000;
const DEFAULT_QQ_OFFICIAL_CHUNK_DELAY_MS: u64 = 600;

pub(in crate::http) async fn get_channels_config(State(state): State<HttpState>) -> Response {
    let (raw, effective) = state.app.runtime().config_manager().config_snapshot().await;
    Json(channels_config_view(
        &raw,
        &effective.extensions.extension_states,
    ))
    .into_response()
}

pub(in crate::http) async fn update_channels_config(
    State(state): State<HttpState>,
    Json(request): Json<UpdateChannelsConfigRequest>,
) -> Response {
    let toggled_extension = request.enabled.is_some();
    if let Err(error) = update_config(&state, |candidate| {
        apply_channels_config_update(candidate, request)
    })
    .await
    {
        return error.into_response();
    }

    if toggled_extension {
        state
            .app
            .event_bus()
            .send_notification(ClientNotification::ExtensionRegistryChanged);
    }

    let (raw, effective) = state.app.runtime().config_manager().config_snapshot().await;
    let config = channels_config_view(&raw, &effective.extensions.extension_states);
    let warning = (!config.enabled
        && (config.telegram.enabled || config.qq.enabled || config.qq_official.enabled))
        .then(|| {
            "astrcode-channels extension is currently disabled; set enabled=true to start channel \
             listeners"
                .to_string()
        });

    Json(UpdateChannelsConfigResponseDto {
        success: true,
        config,
        warning,
    })
    .into_response()
}

pub(in crate::http) fn channels_config_view(
    config: &Config,
    extension_states: &BTreeMap<String, bool>,
) -> ChannelsConfigViewDto {
    let channels = config
        .extensions
        .as_ref()
        .and_then(|extensions| extensions.get(CHANNELS_EXTENSION_ID))
        .and_then(Value::as_object);

    ChannelsConfigViewDto {
        enabled: astrcode_bundled_extensions::extension_enabled(
            extension_states,
            CHANNELS_EXTENSION_ID,
        ),
        telegram: telegram_config_view(channel_section(channels, "telegram")),
        qq: qq_config_view(channel_section(channels, "qq")),
        qq_official: qq_official_config_view(channel_section(channels, "qqOfficial")),
    }
}

fn channel_section<'a>(
    channels: Option<&'a Map<String, Value>>,
    key: &str,
) -> Option<&'a Map<String, Value>> {
    channels
        .and_then(|map| map.get(key))
        .and_then(Value::as_object)
}

fn telegram_config_view(map: Option<&Map<String, Value>>) -> TelegramChannelConfigViewDto {
    let bot_token = json_optional_string(map, "botToken");
    let bot_token_env = json_optional_string(map, "botTokenEnv");
    TelegramChannelConfigViewDto {
        enabled: json_bool(map, "enabled", false),
        has_bot_token: resolve_secret_value(bot_token.as_deref(), bot_token_env.as_deref())
            .is_some(),
        bot_token_env,
        allowed_chat_ids: json_string_list(map, "allowedChatIds"),
        allowed_origins: json_string_list(map, "allowedOrigins"),
        allow_all_chats: json_bool(map, "allowAllChats", false),
        group_require_mention: json_bool(map, "groupRequireMention", true),
        wake_prefixes: json_string_list(map, "wakePrefixes"),
        register_commands: json_bool(map, "registerCommands", false),
        streaming: json_bool(map, "streaming", false),
        send_typing: json_bool(map, "sendTyping", true),
        request_timeout_secs: json_u64(map, "requestTimeoutSecs", DEFAULT_REQUEST_TIMEOUT_SECS),
        poll_timeout_secs: json_u64(map, "pollTimeoutSecs", DEFAULT_TELEGRAM_POLL_TIMEOUT_SECS),
        max_reply_chars: json_usize(map, "maxReplyChars", DEFAULT_TELEGRAM_MAX_REPLY_CHARS),
    }
}

fn qq_config_view(map: Option<&Map<String, Value>>) -> QqChannelConfigViewDto {
    let access_token = json_optional_string(map, "accessToken");
    let access_token_env = json_optional_string(map, "accessTokenEnv");
    QqChannelConfigViewDto {
        enabled: json_bool(map, "enabled", false),
        instance_id: json_string_or(map, "instanceId", DEFAULT_INSTANCE_ID),
        mode: json_enum(map, "mode", QqTransportModeDto::ReverseWs),
        listen_host: json_string_or(map, "listenHost", DEFAULT_LISTEN_HOST),
        listen_port: json_u16(map, "listenPort", DEFAULT_QQ_LISTEN_PORT),
        ws_path: json_string_or(map, "wsPath", DEFAULT_QQ_WS_PATH),
        ws_url: json_optional_string(map, "wsUrl"),
        has_access_token: resolve_secret_value(
            access_token.as_deref(),
            access_token_env.as_deref(),
        )
        .is_some(),
        access_token_env,
        allowed_user_ids: json_string_list(map, "allowedUserIds"),
        allowed_group_ids: json_string_list(map, "allowedGroupIds"),
        allowed_origins: json_string_list(map, "allowedOrigins"),
        allow_all_private: json_bool(map, "allowAllPrivate", false),
        allow_all_groups: json_bool(map, "allowAllGroups", false),
        group_require_mention: json_bool(map, "groupRequireMention", true),
        wake_prefixes: json_string_list(map, "wakePrefixes"),
        reply_with_quote: json_bool(map, "replyWithQuote", true),
        reply_with_at_in_group: json_bool(map, "replyWithAtInGroup", true),
        action_timeout_secs: json_u64(map, "actionTimeoutSecs", DEFAULT_REQUEST_TIMEOUT_SECS),
        reconnect_interval_secs: json_u64(
            map,
            "reconnectIntervalSecs",
            DEFAULT_RECONNECT_INTERVAL_SECS,
        ),
        max_reply_chars: json_usize(map, "maxReplyChars", DEFAULT_QQ_MAX_REPLY_CHARS),
        chunk_delay_ms: json_u64(map, "chunkDelayMs", DEFAULT_QQ_CHUNK_DELAY_MS),
    }
}

fn qq_official_config_view(map: Option<&Map<String, Value>>) -> QqOfficialChannelConfigViewDto {
    let app_id = json_optional_string(map, "appId");
    let app_id_env = json_optional_string(map, "appIdEnv");
    let client_secret = json_optional_string(map, "clientSecret");
    let client_secret_env = json_optional_string(map, "clientSecretEnv");
    QqOfficialChannelConfigViewDto {
        enabled: json_bool(map, "enabled", false),
        instance_id: json_string_or(map, "instanceId", DEFAULT_INSTANCE_ID),
        mode: json_enum(map, "mode", QqOfficialTransportModeDto::Webhook),
        app_id: app_id.clone(),
        has_app_id: resolve_secret_value(app_id.as_deref(), app_id_env.as_deref()).is_some(),
        app_id_env,
        has_client_secret: resolve_secret_value(
            client_secret.as_deref(),
            client_secret_env.as_deref(),
        )
        .is_some(),
        client_secret_env,
        sandbox: json_bool(map, "sandbox", false),
        listen_host: json_string_or(map, "listenHost", DEFAULT_LISTEN_HOST),
        listen_port: json_u16(map, "listenPort", DEFAULT_QQ_OFFICIAL_LISTEN_PORT),
        webhook_path: json_string_or(map, "webhookPath", DEFAULT_QQ_OFFICIAL_WEBHOOK_PATH),
        enable_group_c2c: json_bool(map, "enableGroupC2c", true),
        enable_public_guild: json_bool(map, "enablePublicGuild", true),
        enable_private_guild: json_bool(map, "enablePrivateGuild", false),
        enable_guild_dm: json_bool(map, "enableGuildDm", false),
        allowed_user_ids: json_string_list(map, "allowedUserIds"),
        allowed_group_ids: json_string_list(map, "allowedGroupIds"),
        allowed_channel_ids: json_string_list(map, "allowedChannelIds"),
        allowed_origins: json_string_list(map, "allowedOrigins"),
        allow_all_private: json_bool(map, "allowAllPrivate", false),
        allow_all_groups: json_bool(map, "allowAllGroups", false),
        allow_all_guilds: json_bool(map, "allowAllGuilds", false),
        group_require_mention: json_bool(map, "groupRequireMention", true),
        wake_prefixes: json_string_list(map, "wakePrefixes"),
        request_timeout_secs: json_u64(map, "requestTimeoutSecs", DEFAULT_REQUEST_TIMEOUT_SECS),
        reconnect_interval_secs: json_u64(
            map,
            "reconnectIntervalSecs",
            DEFAULT_RECONNECT_INTERVAL_SECS,
        ),
        max_reply_chars: json_usize(map, "maxReplyChars", DEFAULT_QQ_OFFICIAL_MAX_REPLY_CHARS),
        chunk_delay_ms: json_u64(map, "chunkDelayMs", DEFAULT_QQ_OFFICIAL_CHUNK_DELAY_MS),
    }
}

fn apply_channels_config_update(
    candidate: &mut Config,
    request: UpdateChannelsConfigRequest,
) -> Result<(), ConfigRequestError> {
    if let Some(enabled) = request.enabled {
        candidate
            .runtime
            .extension_states
            .get_or_insert_with(BTreeMap::new)
            .insert(CHANNELS_EXTENSION_ID.to_string(), enabled);
    }

    if request.telegram.is_none() && request.qq.is_none() && request.qq_official.is_none() {
        return Ok(());
    }

    let extensions = candidate.extensions.get_or_insert_with(Default::default);
    let channels_val = extensions
        .entry(CHANNELS_EXTENSION_ID.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let mut channels_obj = match std::mem::take(channels_val) {
        Value::Object(map) => map,
        _ => Map::new(),
    };

    if let Some(telegram) = request.telegram {
        mutate_channel_section(&mut channels_obj, "telegram", |section| {
            apply_telegram_update(section, telegram);
        });
    }
    if let Some(qq) = request.qq {
        mutate_channel_section(&mut channels_obj, "qq", |section| {
            apply_qq_update(section, qq)?;
            Ok(())
        })?;
    }
    if let Some(qq_official) = request.qq_official {
        mutate_channel_section(&mut channels_obj, "qqOfficial", |section| {
            apply_qq_official_update(section, qq_official)?;
            Ok(())
        })?;
    }

    *channels_val = Value::Object(channels_obj);
    Ok(())
}

fn mutate_channel_section<R>(
    channels_obj: &mut Map<String, Value>,
    key: &str,
    mutate: impl FnOnce(&mut Map<String, Value>) -> R,
) -> R {
    let mut section = match channels_obj.remove(key) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let result = mutate(&mut section);
    channels_obj.insert(key.to_string(), Value::Object(section));
    result
}

fn apply_telegram_update(
    section: &mut Map<String, Value>,
    req: UpdateTelegramChannelConfigRequest,
) {
    set_optional_bool(section, "enabled", req.enabled);
    set_secret(
        section,
        "botToken",
        req.bot_token.as_deref(),
        req.clear_bot_token,
    );
    set_optional_string(section, "botTokenEnv", req.bot_token_env.as_deref());
    set_string_list(section, "allowedChatIds", req.allowed_chat_ids);
    set_string_list(section, "allowedOrigins", req.allowed_origins);
    set_optional_bool(section, "allowAllChats", req.allow_all_chats);
    set_optional_bool(section, "groupRequireMention", req.group_require_mention);
    set_string_list(section, "wakePrefixes", req.wake_prefixes);
    set_optional_bool(section, "registerCommands", req.register_commands);
    set_optional_bool(section, "streaming", req.streaming);
    set_optional_bool(section, "sendTyping", req.send_typing);
    set_optional_u64(section, "requestTimeoutSecs", req.request_timeout_secs);
    set_optional_u64(section, "pollTimeoutSecs", req.poll_timeout_secs);
    set_optional_usize(section, "maxReplyChars", req.max_reply_chars);
}

fn apply_qq_update(
    section: &mut Map<String, Value>,
    req: UpdateQqChannelConfigRequest,
) -> Result<(), ConfigRequestError> {
    set_optional_bool(section, "enabled", req.enabled);
    set_trimmed_string(section, "instanceId", req.instance_id.as_deref());
    if let Some(mode) = req.mode {
        let serialized = serde_json::to_value(mode)
            .map_err(|error| ConfigRequestError::new("invalid_qq_mode", error))?;
        section.insert("mode".to_string(), serialized);
    }
    set_trimmed_string(section, "listenHost", req.listen_host.as_deref());
    set_optional_u16(section, "listenPort", req.listen_port);
    set_trimmed_string(section, "wsPath", req.ws_path.as_deref());
    set_optional_string(section, "wsUrl", req.ws_url.as_deref());
    set_secret(
        section,
        "accessToken",
        req.access_token.as_deref(),
        req.clear_access_token,
    );
    set_optional_string(section, "accessTokenEnv", req.access_token_env.as_deref());
    set_string_list(section, "allowedUserIds", req.allowed_user_ids);
    set_string_list(section, "allowedGroupIds", req.allowed_group_ids);
    set_string_list(section, "allowedOrigins", req.allowed_origins);
    set_optional_bool(section, "allowAllPrivate", req.allow_all_private);
    set_optional_bool(section, "allowAllGroups", req.allow_all_groups);
    set_optional_bool(section, "groupRequireMention", req.group_require_mention);
    set_string_list(section, "wakePrefixes", req.wake_prefixes);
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

fn apply_qq_official_update(
    section: &mut Map<String, Value>,
    req: UpdateQqOfficialChannelConfigRequest,
) -> Result<(), ConfigRequestError> {
    set_optional_bool(section, "enabled", req.enabled);
    set_trimmed_string(section, "instanceId", req.instance_id.as_deref());
    if let Some(mode) = req.mode {
        let serialized = serde_json::to_value(mode)
            .map_err(|error| ConfigRequestError::new("invalid_qq_official_mode", error))?;
        section.insert("mode".to_string(), serialized);
    }
    set_optional_string(section, "appId", req.app_id.as_deref());
    set_optional_string(section, "appIdEnv", req.app_id_env.as_deref());
    set_secret(
        section,
        "clientSecret",
        req.client_secret.as_deref(),
        req.clear_client_secret,
    );
    set_optional_string(section, "clientSecretEnv", req.client_secret_env.as_deref());
    set_optional_bool(section, "sandbox", req.sandbox);
    set_trimmed_string(section, "listenHost", req.listen_host.as_deref());
    set_optional_u16(section, "listenPort", req.listen_port);
    set_trimmed_string(section, "webhookPath", req.webhook_path.as_deref());
    set_optional_bool(section, "enableGroupC2c", req.enable_group_c2c);
    set_optional_bool(section, "enablePublicGuild", req.enable_public_guild);
    set_optional_bool(section, "enablePrivateGuild", req.enable_private_guild);
    set_optional_bool(section, "enableGuildDm", req.enable_guild_dm);
    set_string_list(section, "allowedUserIds", req.allowed_user_ids);
    set_string_list(section, "allowedGroupIds", req.allowed_group_ids);
    set_string_list(section, "allowedChannelIds", req.allowed_channel_ids);
    set_string_list(section, "allowedOrigins", req.allowed_origins);
    set_optional_bool(section, "allowAllPrivate", req.allow_all_private);
    set_optional_bool(section, "allowAllGroups", req.allow_all_groups);
    set_optional_bool(section, "allowAllGuilds", req.allow_all_guilds);
    set_optional_bool(section, "groupRequireMention", req.group_require_mention);
    set_string_list(section, "wakePrefixes", req.wake_prefixes);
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

fn json_bool(map: Option<&Map<String, Value>>, key: &str, default: bool) -> bool {
    map.and_then(|m| m.get(key))
        .and_then(Value::as_bool)
        .unwrap_or(default)
}

fn json_u64(map: Option<&Map<String, Value>>, key: &str, default: u64) -> u64 {
    map.and_then(|m| m.get(key))
        .and_then(Value::as_u64)
        .unwrap_or(default)
}

fn json_u16(map: Option<&Map<String, Value>>, key: &str, default: u16) -> u16 {
    map.and_then(|m| m.get(key))
        .and_then(Value::as_u64)
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(default)
}

fn json_usize(map: Option<&Map<String, Value>>, key: &str, default: usize) -> usize {
    map.and_then(|m| m.get(key))
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(default)
}

fn json_optional_string(map: Option<&Map<String, Value>>, key: &str) -> Option<String> {
    map.and_then(|m| m.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn json_string_or(map: Option<&Map<String, Value>>, key: &str, default: &str) -> String {
    json_optional_string(map, key).unwrap_or_else(|| default.to_string())
}

fn json_enum<T: DeserializeOwned>(map: Option<&Map<String, Value>>, key: &str, default: T) -> T {
    map.and_then(|m| m.get(key))
        .and_then(|value| serde_json::from_value::<T>(value.clone()).ok())
        .unwrap_or(default)
}

fn json_string_list(map: Option<&Map<String, Value>>, key: &str) -> Vec<String> {
    map.and_then(|m| m.get(key))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn set_optional_bool(map: &mut Map<String, Value>, key: &str, value: Option<bool>) {
    if let Some(flag) = value {
        map.insert(key.to_string(), Value::Bool(flag));
    }
}

fn set_optional_u64(map: &mut Map<String, Value>, key: &str, value: Option<u64>) {
    if let Some(num) = value {
        map.insert(key.to_string(), serde_json::json!(num));
    }
}

fn set_optional_u16(map: &mut Map<String, Value>, key: &str, value: Option<u16>) {
    if let Some(num) = value {
        map.insert(key.to_string(), serde_json::json!(num));
    }
}

fn set_optional_usize(map: &mut Map<String, Value>, key: &str, value: Option<usize>) {
    if let Some(num) = value {
        map.insert(key.to_string(), serde_json::json!(num));
    }
}

fn set_trimmed_string(map: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    if let Some(raw) = value {
        map.insert(key.to_string(), Value::String(raw.trim().to_string()));
    }
}

fn set_optional_string(map: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    let Some(raw) = value else {
        return;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        map.remove(key);
    } else {
        map.insert(key.to_string(), Value::String(trimmed.to_string()));
    }
}

fn set_secret(map: &mut Map<String, Value>, key: &str, value: Option<&str>, clear: bool) {
    if clear {
        map.remove(key);
        return;
    }
    if let Some(trimmed) = value.map(str::trim).filter(|v| !v.is_empty()) {
        map.insert(key.to_string(), Value::String(trimmed.to_string()));
    }
}

fn set_string_list(map: &mut Map<String, Value>, key: &str, value: Option<Vec<String>>) {
    let Some(items) = value else {
        return;
    };
    let mut seen = HashSet::new();
    let cleaned: Vec<String> = items
        .into_iter()
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty() && seen.insert(item.clone()))
        .collect();
    if cleaned.is_empty() {
        map.remove(key);
    } else {
        map.insert(key.to_string(), serde_json::json!(cleaned));
    }
}
