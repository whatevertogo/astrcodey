//! Authenticated HTTP routes owned by `astrcode-channels` for runtime inspection and actions.

use std::{sync::Arc, time::Duration};

use astrcode_extension_sdk::{
    config::resolve_secret_value,
    extension::{
        ExtensionError, ExtensionHttpHandler, ExtensionHttpMethod, ExtensionHttpResponse,
        HttpContext,
    },
};
use parking_lot::Mutex as ParkingMutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{ClientRequestBuilder, http::Uri},
};
use url::Url;

use crate::{
    config::{ChannelsConfig, QqOfficialTransportMode, QqTransportMode},
    qq::transport::OneBotConnectionHub,
    qq_official::api::{HttpQqOfficialApi, QqOfficialApi},
    router::ChannelRouter,
    status::{ChannelHealthStateDto, ChannelStatusTracker, sanitize_secret},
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
    #[serde(default)]
    bot_token: Option<String>,
    #[serde(default)]
    bot_token_env: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    ws_url: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    access_token_env: Option<String>,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    app_id_env: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    client_secret_env: Option<String>,
    #[serde(default)]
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

async fn handle_unbind(
    ctx: &HttpContext,
    rt: &ChannelsRuntime,
) -> Result<ExtensionHttpResponse, ExtensionError> {
    let payload = match ctx.json::<UnbindSessionRequest>() {
        Ok(req) => req,
        Err(error) => {
            return Ok(ExtensionHttpResponse::error(
                400,
                "invalid_input",
                error.to_string(),
            ));
        },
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
    let req = match ctx.json::<ChannelTestRequest>() {
        Ok(req) => req,
        Err(error) => {
            return Ok(ExtensionHttpResponse::error(
                400,
                "invalid_input",
                error.to_string(),
            ));
        },
    };

    let response = match req.channel {
        TestChannelKind::Telegram => {
            let Some(token) = resolve_test_secret(
                req.bot_token.as_deref(),
                req.bot_token_env.as_deref(),
                rt.config.telegram.bot_token.as_deref(),
                rt.config.telegram.bot_token_env.as_deref(),
            ) else {
                return json_response(
                    200,
                    ChannelTestResponse {
                        ok: false,
                        channel: "telegram",
                        message: "telegram botToken or botTokenEnv is missing or unset".to_owned(),
                        details: None,
                    },
                );
            };
            let api = HttpTelegramApi::new();
            test_telegram_connection(&api, &token, TEST_HTTP_TIMEOUT_SECS).await
        },
        TestChannelKind::Qq => {
            let mode = match parse_qq_test_mode(req.mode.as_deref()) {
                Ok(override_mode) => override_mode.unwrap_or(rt.config.qq.mode),
                Err(message) => {
                    return Ok(ExtensionHttpResponse::error(400, "invalid_input", message));
                },
            };
            test_qq_connection(&req, rt, mode).await
        },
        TestChannelKind::QqOfficial => {
            let mode = match parse_qq_official_test_mode(req.mode.as_deref()) {
                Ok(override_mode) => override_mode.unwrap_or(rt.config.qq_official.mode),
                Err(message) => {
                    return Ok(ExtensionHttpResponse::error(400, "invalid_input", message));
                },
            };
            let sandbox = req.sandbox.unwrap_or(rt.config.qq_official.sandbox);
            let Some(app_id) = resolve_test_secret(
                req.app_id.as_deref(),
                req.app_id_env.as_deref(),
                rt.config.qq_official.app_id.as_deref(),
                rt.config.qq_official.app_id_env.as_deref(),
            ) else {
                return json_response(
                    200,
                    ChannelTestResponse {
                        ok: false,
                        channel: "qqOfficial",
                        message: "qqOfficial appId or appIdEnv is missing or unset".to_owned(),
                        details: None,
                    },
                );
            };
            let Some(client_secret) = resolve_test_secret(
                req.client_secret.as_deref(),
                req.client_secret_env.as_deref(),
                rt.config.qq_official.client_secret.as_deref(),
                rt.config.qq_official.client_secret_env.as_deref(),
            ) else {
                return json_response(
                    200,
                    ChannelTestResponse {
                        ok: false,
                        channel: "qqOfficial",
                        message: "qqOfficial clientSecret or clientSecretEnv is missing or unset"
                            .to_owned(),
                        details: None,
                    },
                );
            };
            let api = HttpQqOfficialApi::new(
                app_id.clone(),
                client_secret.clone(),
                sandbox,
                TEST_HTTP_TIMEOUT_SECS,
            );
            test_qq_official_connection(&api, &app_id, &client_secret, sandbox, mode).await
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
        Err(error) => ChannelTestResponse {
            ok: false,
            channel: "telegram",
            message: format!(
                "telegram getMe failed: {}",
                sanitize_secret(&error.to_string(), token)
            ),
            details: None,
        },
    }
}

pub(crate) async fn test_qq_official_connection(
    api: &dyn QqOfficialApi,
    app_id: &str,
    client_secret: &str,
    sandbox: bool,
    mode: QqOfficialTransportMode,
) -> ChannelTestResponse {
    let token = match api.access_token().await {
        Ok(token) => token,
        Err(error) => {
            return ChannelTestResponse {
                ok: false,
                channel: "qqOfficial",
                message: format!(
                    "qqOfficial authentication failed: {}",
                    sanitize_secret(&error.to_string(), client_secret)
                ),
                details: None,
            };
        },
    };

    match mode {
        QqOfficialTransportMode::Webhook => ChannelTestResponse {
            ok: true,
            channel: "qqOfficial",
            message: "qqOfficial credentials verified".to_owned(),
            details: Some(json!({
                "appId": app_id,
                "sandbox": sandbox,
                "mode": "webhook",
            })),
        },
        QqOfficialTransportMode::Websocket => match api.get_gateway_url().await {
            Ok(gateway_url) => ChannelTestResponse {
                ok: true,
                channel: "qqOfficial",
                message: "qqOfficial credentials and gateway endpoint verified".to_owned(),
                details: Some(json!({
                    "appId": app_id,
                    "sandbox": sandbox,
                    "mode": "websocket",
                    "gatewayUrl": gateway_url,
                })),
            },
            Err(error) => {
                let sanitized =
                    sanitize_secret(&sanitize_secret(&error.to_string(), client_secret), &token);
                ChannelTestResponse {
                    ok: false,
                    channel: "qqOfficial",
                    message: format!("qqOfficial token ok, but gateway probe failed: {sanitized}"),
                    details: Some(json!({
                        "appId": app_id,
                        "sandbox": sandbox,
                        "mode": "websocket",
                    })),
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
            } else if snapshot.qq.state == ChannelHealthStateDto::Listening {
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
                    "state": snapshot.qq.state,
                    "activeConnections": snapshot.qq.active_connections,
                    "connectedSelfIds": snapshot.qq.connected_self_ids,
                    "lastError": snapshot.qq.last_error,
                })),
            }
        },
        QqTransportMode::ForwardWs => {
            let ws_url = req
                .ws_url
                .as_deref()
                .and_then(trimmed_non_empty)
                .map(str::to_owned)
                .or_else(|| {
                    rt.config
                        .qq
                        .ws_url
                        .as_deref()
                        .and_then(trimmed_non_empty)
                        .map(str::to_owned)
                });
            let Some(ws_url) = ws_url else {
                return ChannelTestResponse {
                    ok: false,
                    channel: "qq",
                    message: "qq wsUrl is required in forwardWs mode".to_owned(),
                    details: None,
                };
            };
            let access_token = resolve_test_secret(
                req.access_token.as_deref(),
                req.access_token_env.as_deref(),
                rt.config.qq.access_token.as_deref(),
                rt.config.qq.access_token_env.as_deref(),
            );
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
            return ChannelTestResponse {
                ok: false,
                channel: "qq",
                message: "qq wsUrl must use ws:// or wss:// and include a host".to_owned(),
                details: None,
            };
        },
        Err(error) => {
            return ChannelTestResponse {
                ok: false,
                channel: "qq",
                message: format!("invalid qq wsUrl: {error}"),
                details: None,
            };
        },
    };
    let uri: Uri = match parsed.as_str().parse() {
        Ok(uri) => uri,
        Err(error) => {
            return ChannelTestResponse {
                ok: false,
                channel: "qq",
                message: format!("invalid qq wsUrl: {error}"),
                details: None,
            };
        },
    };

    let mut builder = ClientRequestBuilder::new(uri);
    if let Some(token) = access_token.filter(|token| !token.is_empty()) {
        builder = builder.with_header("Authorization", format!("Bearer {token}"));
    }

    let secret = access_token.unwrap_or("");
    match tokio::time::timeout(
        Duration::from_secs(TEST_WS_TIMEOUT_SECS),
        connect_async(builder),
    )
    .await
    {
        Ok(Ok((mut ws_stream, _))) => {
            let _ = ws_stream.close(None).await;
            ChannelTestResponse {
                ok: true,
                channel: "qq",
                message: format!("connected to OneBot forwardWs {ws_url}"),
                details: Some(json!({
                    "mode": "forwardWs",
                    "wsUrl": ws_url,
                })),
            }
        },
        Ok(Err(error)) => ChannelTestResponse {
            ok: false,
            channel: "qq",
            message: format!(
                "OneBot forwardWs connection failed: {}",
                sanitize_secret(&error.to_string(), secret)
            ),
            details: Some(json!({
                "mode": "forwardWs",
                "wsUrl": ws_url,
            })),
        },
        Err(_) => ChannelTestResponse {
            ok: false,
            channel: "qq",
            message: format!("OneBot forwardWs connection timed out after {TEST_WS_TIMEOUT_SECS}s"),
            details: Some(json!({
                "mode": "forwardWs",
                "wsUrl": ws_url,
            })),
        },
    }
}

fn resolve_test_secret(
    inline_override: Option<&str>,
    env_override: Option<&str>,
    saved_inline: Option<&str>,
    saved_env: Option<&str>,
) -> Option<String> {
    let effective_inline = match inline_override {
        Some(raw) => trimmed_non_empty(raw),
        None => saved_inline.and_then(trimmed_non_empty),
    };
    let effective_env = match env_override {
        Some(raw) => trimmed_non_empty(raw),
        None => saved_env.and_then(trimmed_non_empty),
    };
    resolve_secret_value(effective_inline, effective_env)
}

fn trimmed_non_empty(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn parse_qq_test_mode(raw: Option<&str>) -> Result<Option<QqTransportMode>, String> {
    let Some(raw) = raw.and_then(trimmed_non_empty) else {
        return Ok(None);
    };
    match raw {
        "reverseWs" => Ok(Some(QqTransportMode::ReverseWs)),
        "forwardWs" => Ok(Some(QqTransportMode::ForwardWs)),
        _ => Err(format!(
            "unsupported qq mode `{raw}`; expected reverseWs or forwardWs"
        )),
    }
}

fn parse_qq_official_test_mode(
    raw: Option<&str>,
) -> Result<Option<QqOfficialTransportMode>, String> {
    let Some(raw) = raw.and_then(trimmed_non_empty) else {
        return Ok(None);
    };
    match raw {
        "webhook" => Ok(Some(QqOfficialTransportMode::Webhook)),
        "websocket" => Ok(Some(QqOfficialTransportMode::Websocket)),
        _ => Err(format!(
            "unsupported qqOfficial mode `{raw}`; expected webhook or websocket"
        )),
    }
}
