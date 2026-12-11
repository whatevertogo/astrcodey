//! Authenticated HTTP routes owned by `astrcode-channels` for runtime inspection and actions.

use std::{sync::Arc, time::Duration};

use astrcode_extension_sdk::{
    config::{non_empty_trimmed, resolve_secret_value},
    extension::{
        ExtensionError, ExtensionHttpHandler, ExtensionHttpMethod, ExtensionHttpResponse,
        HttpContext,
    },
};
use parking_lot::Mutex as ParkingMutex;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio_tungstenite::connect_async;
use url::Url;

use crate::{
    config::{ChannelsConfig, QqOfficialTransportMode, QqTransportMode},
    qq::transport::{OneBotConnectionHub, build_forward_ws_request},
    qq_official::api::{HttpQqOfficialApi, QqOfficialApi},
    router::ChannelRouter,
    status::{
        ChannelHealthStateDto, ChannelStatusTracker, sanitize_secret, sanitize_url_and_secrets,
        sanitize_url_for_display,
    },
    telegram::api::{HttpTelegramApi, TelegramApi},
};

const TEST_HTTP_TIMEOUT_SECS: u64 = 10;
const TEST_WS_TIMEOUT_SECS: u64 = 5;

pub(crate) struct ChannelsRuntime {
    pub(crate) config: ChannelsConfig,
    pub(crate) router: Arc<ChannelRouter>,
    pub(crate) status: Arc<ChannelStatusTracker>,
    pub(crate) qq_hub: Arc<OneBotConnectionHub>,
}

pub(crate) struct ChannelsHttpHandler {
    runtime: Arc<ParkingMutex<Option<Arc<ChannelsRuntime>>>>,
}

impl ChannelsHttpHandler {
    pub(crate) fn new(runtime: Arc<ParkingMutex<Option<Arc<ChannelsRuntime>>>>) -> Self {
        Self { runtime }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnbindSessionRequest {
    account_scope: String,
    umo: String,
    #[serde(default)]
    dispose_session: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum TestChannelKind {
    Telegram,
    Qq,
    QqOfficial,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChannelTestRequest {
    channel: TestChannelKind,
    bot_token: Option<String>,
    bot_token_env: Option<String>,
    mode: Option<String>,
    ws_url: Option<String>,
    access_token: Option<String>,
    access_token_env: Option<String>,
    app_id: Option<String>,
    app_id_env: Option<String>,
    client_secret: Option<String>,
    client_secret_env: Option<String>,
    sandbox: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChannelTestResponse {
    pub(crate) ok: bool,
    pub(crate) channel: &'static str,
    pub(crate) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) details: Option<Value>,
}

impl ChannelTestResponse {
    fn err(channel: &'static str, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            channel,
            message: message.into(),
            details: None,
        }
    }
}

#[async_trait::async_trait]
impl ExtensionHttpHandler for ChannelsHttpHandler {
    async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        let runtime = self.runtime.lock().as_ref().map(Arc::clone);
        let Some(rt) = runtime else {
            return Ok(ExtensionHttpResponse::error(
                503,
                "channels_not_running",
                "channels runtime is not active",
            ));
        };

        let request = ctx.request();
        match (request.method, request.path.as_str()) {
            (ExtensionHttpMethod::Get, "/status") => json_response(
                200,
                rt.status.snapshot(&rt.qq_hub, rt.router.session_count()),
            ),
            (ExtensionHttpMethod::Get, "/sessions") => {
                json_response(200, json!({ "sessions": rt.router.list_sessions() }))
            },
            (ExtensionHttpMethod::Post, "/sessions/unbind") => handle_unbind(&ctx, &rt).await,
            (ExtensionHttpMethod::Get, "/rejected") => {
                json_response(200, json!({ "rejected": rt.status.list_rejected() }))
            },
            (ExtensionHttpMethod::Delete, "/rejected") => {
                let cleared = rt.status.clear_rejected();
                json_response(200, json!({ "cleared": cleared }))
            },
            (ExtensionHttpMethod::Post, "/test") => handle_test(&ctx, &rt).await,
            _ => Ok(ExtensionHttpResponse::error(
                404,
                "not_found",
                "channel route not found",
            )),
        }
    }
}

fn json_response(
    status: u16,
    payload: impl Serialize,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let body = serde_json::to_value(payload).map_err(|error| {
        ExtensionError::Internal(format!("serialize channel http json: {error}"))
    })?;
    Ok(ExtensionHttpResponse::json(status, body))
}

fn parse_json_or_400<T: DeserializeOwned>(ctx: &HttpContext) -> Result<T, ExtensionHttpResponse> {
    ctx.json::<T>()
        .map_err(|error| ExtensionHttpResponse::error(400, "invalid_input", error.to_string()))
}

async fn handle_unbind(
    ctx: &HttpContext,
    rt: &ChannelsRuntime,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let payload: UnbindSessionRequest = match parse_json_or_400(ctx) {
        Ok(req) => req,
        Err(resp) => return Ok(resp),
    };
    let account_scope = payload.account_scope.trim();
    let umo = payload.umo.trim();
    if account_scope.is_empty() || umo.is_empty() {
        return Ok(ExtensionHttpResponse::error(
            400,
            "invalid_input",
            "accountScope and umo must not be empty",
        ));
    }

    let removed_session = rt
        .router
        .unbind_session(account_scope, umo, payload.dispose_session)
        .await?;
    Ok(ExtensionHttpResponse::json(
        200,
        json!({
            "removed": removed_session.is_some(),
            "sessionId": removed_session,
        }),
    ))
}

async fn handle_test(
    ctx: &HttpContext,
    rt: &ChannelsRuntime,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let req: ChannelTestRequest = match parse_json_or_400(ctx) {
        Ok(req) => req,
        Err(resp) => return Ok(resp),
    };

    let response = match req.channel {
        TestChannelKind::Telegram => {
            let token = match resolve_test_secret(
                req.bot_token.as_deref(),
                req.bot_token_env.as_deref(),
                rt.config.telegram.bot_token.as_deref(),
                rt.config.telegram.bot_token_env.as_deref(),
            ) {
                Ok(Some(resolved)) => resolved.value,
                Ok(None) => {
                    return json_response(
                        200,
                        ChannelTestResponse::err(
                            "telegram",
                            "telegram botToken or botTokenEnv is missing or unset",
                        ),
                    );
                },
                Err(error) => {
                    return json_response(200, ChannelTestResponse::err("telegram", error));
                },
            };
            let api = HttpTelegramApi::new();
            test_telegram_connection(&api, &token, TEST_HTTP_TIMEOUT_SECS).await
        },
        TestChannelKind::Qq => {
            let mode = match parse_test_mode::<QqTransportMode>(
                req.mode.as_deref(),
                "qq",
                "reverseWs or forwardWs",
            ) {
                Ok(override_mode) => override_mode.unwrap_or(rt.config.qq.mode),
                Err(message) => {
                    return Ok(ExtensionHttpResponse::error(400, "invalid_input", message));
                },
            };
            test_qq_connection(&req, rt, mode).await
        },
        TestChannelKind::QqOfficial => {
            let mode = match parse_test_mode::<QqOfficialTransportMode>(
                req.mode.as_deref(),
                "qqOfficial",
                "webhook or websocket",
            ) {
                Ok(override_mode) => override_mode.unwrap_or(rt.config.qq_official.mode),
                Err(message) => {
                    return Ok(ExtensionHttpResponse::error(400, "invalid_input", message));
                },
            };
            let sandbox = req.sandbox.unwrap_or(rt.config.qq_official.sandbox);
            let resolved_app_id = match resolve_test_secret(
                req.app_id.as_deref(),
                req.app_id_env.as_deref(),
                rt.config.qq_official.app_id.as_deref(),
                rt.config.qq_official.app_id_env.as_deref(),
            ) {
                Ok(Some(resolved)) => resolved,
                Ok(None) => {
                    return json_response(
                        200,
                        ChannelTestResponse::err(
                            "qqOfficial",
                            "qqOfficial appId or appIdEnv is missing or unset",
                        ),
                    );
                },
                Err(error) => {
                    return json_response(200, ChannelTestResponse::err("qqOfficial", error));
                },
            };
            let resolved_client_secret = match resolve_test_secret(
                req.client_secret.as_deref(),
                req.client_secret_env.as_deref(),
                rt.config.qq_official.client_secret.as_deref(),
                rt.config.qq_official.client_secret_env.as_deref(),
            ) {
                Ok(Some(resolved)) => resolved,
                Ok(None) => {
                    return json_response(
                        200,
                        ChannelTestResponse::err(
                            "qqOfficial",
                            "qqOfficial clientSecret or clientSecretEnv is missing or unset",
                        ),
                    );
                },
                Err(error) => {
                    return json_response(200, ChannelTestResponse::err("qqOfficial", error));
                },
            };
            let api = HttpQqOfficialApi::new(
                resolved_app_id.value.clone(),
                resolved_client_secret.value.clone(),
                sandbox,
                TEST_HTTP_TIMEOUT_SECS,
            );
            // Never echo an env-resolved appId back in HTTP responses or diagnostics.
            let display_app_id =
                (!resolved_app_id.from_env).then_some(resolved_app_id.value.as_str());
            let mut secrets_to_scrub = vec![resolved_client_secret.value.as_str()];
            if resolved_app_id.from_env {
                secrets_to_scrub.push(resolved_app_id.value.as_str());
            }
            test_qq_official_connection(&api, display_app_id, &secrets_to_scrub, sandbox, mode)
                .await
        },
    };

    json_response(200, response)
}

pub(crate) async fn test_telegram_connection(
    api: &dyn TelegramApi,
    token: &str,
    timeout_secs: u64,
) -> ChannelTestResponse {
    match api.get_me(token, timeout_secs).await {
        Ok(username) => {
            let message = match &username {
                Some(name) => format!("telegram bot authenticated as @{name}"),
                None => "telegram bot authenticated".to_owned(),
            };
            ChannelTestResponse {
                ok: true,
                channel: "telegram",
                message,
                details: Some(json!({ "botUsername": username })),
            }
        },
        Err(error) => ChannelTestResponse::err(
            "telegram",
            format!(
                "telegram getMe failed: {}",
                sanitize_secret(&error.to_string(), token)
            ),
        ),
    }
}

pub(crate) async fn test_qq_official_connection(
    api: &dyn QqOfficialApi,
    display_app_id: Option<&str>,
    secrets_to_scrub: &[&str],
    sandbox: bool,
    mode: QqOfficialTransportMode,
) -> ChannelTestResponse {
    let scrub_all = |text: &str, extra: Option<&str>| {
        let mut out = text.to_owned();
        for secret in secrets_to_scrub {
            out = sanitize_secret(&out, secret);
        }
        if let Some(extra) = extra {
            out = sanitize_secret(&out, extra);
        }
        out
    };
    let build_details = |mode_label: &str, gateway_url: Option<&str>| {
        let mut map = serde_json::Map::new();
        if let Some(app_id) = display_app_id {
            map.insert("appId".to_owned(), Value::String(app_id.to_owned()));
        }
        map.insert("sandbox".to_owned(), Value::Bool(sandbox));
        map.insert("mode".to_owned(), Value::String(mode_label.to_owned()));
        if let Some(url) = gateway_url {
            map.insert(
                "gatewayUrl".to_owned(),
                Value::String(sanitize_url_for_display(url)),
            );
        }
        Value::Object(map)
    };

    let token = match api.access_token().await {
        Ok(token) => token,
        Err(error) => {
            return ChannelTestResponse::err(
                "qqOfficial",
                format!(
                    "qqOfficial authentication failed: {}",
                    scrub_all(&error.to_string(), None)
                ),
            );
        },
    };

    match mode {
        QqOfficialTransportMode::Webhook => ChannelTestResponse {
            ok: true,
            channel: "qqOfficial",
            message: "qqOfficial credentials verified".to_owned(),
            details: Some(build_details("webhook", None)),
        },
        QqOfficialTransportMode::Websocket => match api.get_gateway_url().await {
            Ok(gateway_url) => ChannelTestResponse {
                ok: true,
                channel: "qqOfficial",
                message: "qqOfficial credentials and gateway endpoint verified".to_owned(),
                details: Some(build_details("websocket", Some(&gateway_url))),
            },
            Err(error) => {
                let sanitized = scrub_all(&error.to_string(), Some(&token));
                ChannelTestResponse {
                    ok: false,
                    channel: "qqOfficial",
                    message: format!("qqOfficial token ok, but gateway probe failed: {sanitized}"),
                    details: Some(build_details("websocket", None)),
                }
            },
        },
    }
}

async fn test_qq_connection(
    req: &ChannelTestRequest,
    rt: &ChannelsRuntime,
    mode: QqTransportMode,
) -> ChannelTestResponse {
    match mode {
        QqTransportMode::ReverseWs => {
            let snapshot = rt.status.snapshot(&rt.qq_hub, rt.router.session_count());
            let (ok, message) = if snapshot.qq.active_connections > 0 {
                (
                    true,
                    format!(
                        "OneBot reverseWs connected ({} client(s))",
                        snapshot.qq.active_connections
                    ),
                )
            } else if snapshot.qq.metrics.state == ChannelHealthStateDto::Listening {
                (
                    false,
                    format!(
                        "OneBot reverseWs listening on {}, waiting for client connection",
                        snapshot.qq.endpoint
                    ),
                )
            } else {
                (false, "OneBot reverseWs listener is not active".to_owned())
            };
            ChannelTestResponse {
                ok,
                channel: "qq",
                message,
                details: Some(json!({
                    "mode": "reverseWs",
                    "endpoint": snapshot.qq.endpoint,
                    "state": snapshot.qq.metrics.state,
                    "activeConnections": snapshot.qq.active_connections,
                    "connectedSelfIds": snapshot.qq.connected_self_ids,
                    "lastError": snapshot.qq.metrics.last_error,
                })),
            }
        },
        QqTransportMode::ForwardWs => {
            let saved_ws_url = non_empty_trimmed(rt.config.qq.ws_url.as_deref());
            let override_ws_url = non_empty_trimmed(req.ws_url.as_deref());
            let (ws_url, endpoint_changed) = match (override_ws_url, saved_ws_url) {
                (Some(requested), Some(saved)) if ws_urls_match(&requested, &saved) => {
                    (saved, false)
                },
                (Some(requested), _) => (requested, true),
                (None, Some(saved)) => (saved, false),
                (None, None) => {
                    return ChannelTestResponse::err(
                        "qq",
                        "qq wsUrl is required in forwardWs mode",
                    );
                },
            };

            let access_token = if endpoint_changed {
                // Never forward saved secrets or host env vars to an unsaved caller-supplied wsUrl.
                if non_empty_trimmed(req.access_token_env.as_deref()).is_some()
                    || non_empty_trimmed(req.access_token.as_deref())
                        .is_some_and(|value| value.starts_with("env:"))
                {
                    return ChannelTestResponse::err(
                        "qq",
                        "cannot resolve environment variables when testing an unsaved wsUrl; save \
                         wsUrl first or provide an explicit inline accessToken",
                    );
                }
                non_empty_trimmed(req.access_token.as_deref())
            } else {
                match resolve_test_secret(
                    req.access_token.as_deref(),
                    req.access_token_env.as_deref(),
                    rt.config.qq.access_token.as_deref(),
                    rt.config.qq.access_token_env.as_deref(),
                ) {
                    Ok(resolved) => resolved.map(|secret| secret.value),
                    Err(error) => return ChannelTestResponse::err("qq", error),
                }
            };
            test_qq_forward_ws(&ws_url, access_token.as_deref()).await
        },
    }
}

pub(crate) async fn test_qq_forward_ws(
    ws_url: &str,
    access_token: Option<&str>,
) -> ChannelTestResponse {
    let parsed = match Url::parse(ws_url) {
        Ok(url) if matches!(url.scheme(), "ws" | "wss") && url.host_str().is_some() => url,
        Ok(_) => {
            return ChannelTestResponse::err(
                "qq",
                "qq wsUrl must use ws:// or wss:// and include a host",
            );
        },
        Err(error) => {
            return ChannelTestResponse::err("qq", format!("invalid qq wsUrl: {error}"));
        },
    };
    let builder = match build_forward_ws_request(parsed.as_str(), access_token) {
        Ok(builder) => builder,
        Err(error) => {
            return ChannelTestResponse::err("qq", format!("invalid qq wsUrl: {error}"));
        },
    };

    let safe_ws_url = sanitize_url_for_display(ws_url);
    let details = Some(json!({
        "mode": "forwardWs",
        "wsUrl": safe_ws_url,
    }));
    let secret = access_token.unwrap_or("");
    let (ok, message) = match tokio::time::timeout(
        Duration::from_secs(TEST_WS_TIMEOUT_SECS),
        connect_async(builder),
    )
    .await
    {
        Ok(Ok((mut ws_stream, _))) => {
            let _ = ws_stream.close(None).await;
            (true, format!("connected to OneBot forwardWs {safe_ws_url}"))
        },
        Ok(Err(error)) => (
            false,
            format!(
                "OneBot forwardWs connection failed: {}",
                sanitize_url_and_secrets(&error.to_string(), ws_url, &[secret])
            ),
        ),
        Err(_) => (
            false,
            format!("OneBot forwardWs connection timed out after {TEST_WS_TIMEOUT_SECS}s"),
        ),
    };
    ChannelTestResponse {
        ok,
        channel: "qq",
        message,
        details,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ResolvedTestSecret {
    pub(crate) value: String,
    pub(crate) from_env: bool,
}

fn ws_urls_match(requested: &str, saved: &str) -> bool {
    let sanitized_saved = sanitize_url_for_display(saved);
    if requested == saved || requested == sanitized_saved {
        return true;
    }
    let Ok(req_url) = Url::parse(requested) else {
        return false;
    };
    Url::parse(saved).is_ok_and(|saved_url| req_url == saved_url)
        || Url::parse(&sanitized_saved).is_ok_and(|sanitized_url| req_url == sanitized_url)
}

fn strip_optional_env_prefix(raw: &str) -> &str {
    raw.strip_prefix("env:").map_or(raw, str::trim)
}

fn is_valid_env_var_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn resolve_single_inline_secret(inline: &str) -> Result<Option<ResolvedTestSecret>, String> {
    if let Some(raw_env) = inline.strip_prefix("env:") {
        return resolve_single_env_secret(raw_env.trim());
    }
    Ok(Some(ResolvedTestSecret {
        value: inline.to_owned(),
        from_env: false,
    }))
}

fn resolve_single_env_secret(raw_env: &str) -> Result<Option<ResolvedTestSecret>, String> {
    let env_name = strip_optional_env_prefix(raw_env);
    if !is_valid_env_var_name(env_name) {
        return Err(format!("invalid environment variable name `{env_name}`"));
    }
    Ok(
        resolve_secret_value(None, Some(env_name)).map(|value| ResolvedTestSecret {
            value,
            from_env: true,
        }),
    )
}

pub(crate) fn resolve_test_secret(
    inline_override: Option<&str>,
    env_override: Option<&str>,
    saved_inline: Option<&str>,
    saved_env: Option<&str>,
) -> Result<Option<ResolvedTestSecret>, String> {
    let inline_override = non_empty_trimmed(inline_override);
    let env_override = non_empty_trimmed(env_override);
    let saved_inline = non_empty_trimmed(saved_inline);
    let saved_env = non_empty_trimmed(saved_env);

    if let Some(inline) = inline_override {
        return resolve_single_inline_secret(&inline);
    }
    if let Some(env_var) = env_override {
        let normalized_override = strip_optional_env_prefix(&env_var);
        let normalized_saved = saved_env.as_deref().map(strip_optional_env_prefix);
        if normalized_saved != Some(normalized_override) {
            return resolve_single_env_secret(&env_var);
        }
    }
    if let Some(inline) = saved_inline
        && let Some(resolved) = resolve_single_inline_secret(&inline)?
    {
        return Ok(Some(resolved));
    }
    if let Some(env_var) = saved_env {
        return resolve_single_env_secret(&env_var);
    }
    Ok(None)
}

fn parse_test_mode<T: DeserializeOwned>(
    raw: Option<&str>,
    channel: &str,
    expected: &str,
) -> Result<Option<T>, String> {
    let Some(raw) = non_empty_trimmed(raw) else {
        return Ok(None);
    };
    serde_json::from_value(Value::String(raw.clone()))
        .map(Some)
        .map_err(|_| format!("unsupported {channel} mode `{raw}`; expected {expected}"))
}
