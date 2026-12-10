//! QQ Official Bot OpenAPI HTTP client and AppAccessToken manager.

use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use super::protocol::QqOfficialError;

const PROD_API_BASE: &str = "https://api.sgroup.qq.com";
const SANDBOX_API_BASE: &str = "https://sandbox.api.sgroup.qq.com";
const TOKEN_URL: &str = "https://bots.qq.com/app/getAppAccessToken";
const TOKEN_REFRESH_MARGIN_SECS: u64 = 60;

#[async_trait::async_trait]
pub(crate) trait QqOfficialApi: Send + Sync {
    async fn access_token(&self) -> Result<String, QqOfficialError>;

    async fn invalidate_token(&self);

    async fn get_gateway_url(&self) -> Result<String, QqOfficialError>;

    async fn send_message(&self, path: &str, body: &Value) -> Result<(), QqOfficialError>;
}

struct CachedToken {
    value: String,
    expires_at: Instant,
}

pub(crate) struct HttpQqOfficialApi {
    client: reqwest::Client,
    app_id: String,
    client_secret: String,
    api_base: String,
    token_url: String,
    request_timeout: Duration,
    token_cache: AsyncMutex<Option<CachedToken>>,
}

impl HttpQqOfficialApi {
    pub(crate) fn new(
        app_id: String,
        client_secret: String,
        sandbox: bool,
        request_timeout_secs: u64,
    ) -> Self {
        let api_base = if sandbox {
            SANDBOX_API_BASE
        } else {
            PROD_API_BASE
        };
        Self::with_endpoints(
            app_id,
            client_secret,
            api_base.to_owned(),
            TOKEN_URL.to_owned(),
            request_timeout_secs,
        )
    }

    pub(crate) fn with_endpoints(
        app_id: String,
        client_secret: String,
        api_base: String,
        token_url: String,
        request_timeout_secs: u64,
    ) -> Self {
        Self {
            client: reqwest::Client::new(),
            app_id,
            client_secret,
            api_base: api_base.trim_end_matches('/').to_owned(),
            token_url,
            request_timeout: Duration::from_secs(request_timeout_secs.max(1)),
            token_cache: AsyncMutex::new(None),
        }
    }

    async fn fetch_fresh_token(&self) -> Result<CachedToken, QqOfficialError> {
        let response = self
            .client
            .post(&self.token_url)
            .timeout(self.request_timeout)
            .json(&json!({
                "appId": self.app_id,
                "clientSecret": self.client_secret,
            }))
            .send()
            .await?;

        let status = response.status();
        let text = response.text().await?;
        if !status.is_success() {
            let safe_text = crate::status::sanitize_secret(&text, &self.client_secret);
            return Err(QqOfficialError::Auth(format!(
                "getAppAccessToken returned HTTP {}: {}",
                status.as_u16(),
                safe_text
            )));
        }

        let parsed: TokenResponse = serde_json::from_str(&text)
            .map_err(|error| QqOfficialError::Auth(format!("invalid token response: {error}")))?;
        let expires_secs = parsed.expires_in_secs().unwrap_or(7200);
        let Some(token) = parsed.access_token.filter(|value| !value.is_empty()) else {
            let reason = crate::status::sanitize_secret(
                &parsed.message.unwrap_or(text),
                &self.client_secret,
            );
            return Err(QqOfficialError::Auth(format!(
                "missing access_token (code={:?}): {reason}",
                parsed.code
            )));
        };

        let effective_ttl = expires_secs
            .saturating_sub(TOKEN_REFRESH_MARGIN_SECS)
            .max(1);
        Ok(CachedToken {
            value: token,
            expires_at: Instant::now() + Duration::from_secs(effective_ttl),
        })
    }

    async fn post_or_get(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, QqOfficialError> {
        let url = format!("{}{}", self.api_base, path);
        for attempt in 0..2 {
            let token = self.access_token().await?;
            let mut req = self
                .client
                .request(method.clone(), &url)
                .timeout(self.request_timeout)
                .header("Authorization", format!("QQBot {token}"))
                .header("X-Union-Appid", &self.app_id);
            if let Some(json_body) = body {
                req = req.json(json_body);
            }

            let response = req.send().await?;
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                self.invalidate_token().await;
                continue;
            }

            let raw = response.text().await?;
            if matches!(status.as_u16(), 200 | 202 | 204) {
                if raw.trim().is_empty() {
                    return Ok(Value::Null);
                }
                return Ok(serde_json::from_str(&raw)?);
            }

            let parsed_error = serde_json::from_str::<ApiErrorBody>(&raw).ok();
            let code = parsed_error.as_ref().and_then(|err| err.code);
            let message = parsed_error
                .and_then(|err| err.message)
                .filter(|msg| !msg.is_empty())
                .unwrap_or(raw);
            return Err(QqOfficialError::Api {
                status: status.as_u16(),
                code,
                message,
            });
        }

        Err(QqOfficialError::Auth(
            "qq official request rejected with HTTP 401 after token refresh".to_owned(),
        ))
    }
}

#[async_trait::async_trait]
impl QqOfficialApi for HttpQqOfficialApi {
    async fn access_token(&self) -> Result<String, QqOfficialError> {
        let mut cache = self.token_cache.lock().await;
        if let Some(cached) = cache.as_ref()
            && Instant::now() < cached.expires_at
        {
            return Ok(cached.value.clone());
        }
        let fresh = self.fetch_fresh_token().await?;
        let token = fresh.value.clone();
        *cache = Some(fresh);
        Ok(token)
    }

    async fn invalidate_token(&self) {
        *self.token_cache.lock().await = None;
    }

    async fn get_gateway_url(&self) -> Result<String, QqOfficialError> {
        let payload = self
            .post_or_get(reqwest::Method::GET, "/gateway/bot", None)
            .await?;
        payload
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| QqOfficialError::Gateway("gateway/bot response missing url".to_owned()))
    }

    async fn send_message(&self, path: &str, body: &Value) -> Result<(), QqOfficialError> {
        let _ = self
            .post_or_get(reqwest::Method::POST, path, Some(body))
            .await?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    expires_in: Option<Value>,
    #[serde(default)]
    code: Option<i64>,
    #[serde(default)]
    message: Option<String>,
}

impl TokenResponse {
    fn expires_in_secs(&self) -> Option<u64> {
        match self.expires_in.as_ref()? {
            Value::Number(num) => num.as_u64(),
            Value::String(text) => text.trim().parse::<u64>().ok(),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct ApiErrorBody {
    #[serde(default)]
    code: Option<i64>,
    #[serde(default)]
    message: Option<String>,
}
