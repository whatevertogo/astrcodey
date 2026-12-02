//! 远端 `/models` 目录发现接口。
//!
//! 复⽤ [`crate::common`] 的连接、鉴权头构建和 HTTP 状态码分类逻辑，
//! 为配置工作台拉取 OpenAI 兼容与 Anthropic 上游可用模型列表。

use std::{collections::BTreeMap, time::Duration};

use astrcode_core::{
    config::ProviderWireFormat,
    llm::{LlmClientConfig, LlmError},
    types::utf8_prefix,
};

use crate::{
    common::{
        base_headers, build_client, classify_error, ensure_header, parse_retry_after_ms,
        read_http_error_body, transport_error,
    },
    wire::anthropic::body::ANTHROPIC_API_VERSION,
};

const MAX_MODELS_LIST_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_BODY_CHARS: usize = 512;

/// 从上游 `/models` 端点解析出的单个模型元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteModelInfo {
    pub id: String,
    pub display_name: Option<String>,
    pub owned_by: Option<String>,
}

/// 根据 `wire_format` 和 `base_url` 推导远端 `/models` 请求 URL。
pub fn models_endpoint_url(wire_format: ProviderWireFormat, base_url: &str) -> String {
    let mut base = base_url.trim().trim_end_matches('/');
    for suffix in ["/chat/completions", "/responses", "/messages"] {
        if let Some(stripped) = base.strip_suffix(suffix) {
            base = stripped.trim_end_matches('/');
            break;
        }
    }

    if base.ends_with("/models") {
        return base.to_string();
    }

    match wire_format {
        ProviderWireFormat::AnthropicMessages => {
            if ends_with_version_segment(base) {
                format!("{base}/models")
            } else {
                format!("{base}/v1/models")
            }
        },
        ProviderWireFormat::OpenAiChatCompletions | ProviderWireFormat::OpenAiResponses => {
            format!("{base}/models")
        },
    }
}

fn ends_with_version_segment(base: &str) -> bool {
    let Some(last_segment) = base.rsplit('/').next() else {
        return false;
    };
    let Some(digits) = last_segment.strip_prefix('v') else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// 请求上游 `/models` 并规范化返回可用模型列表（按模型 ID 升序去重）。
pub async fn fetch_remote_models(
    wire_format: ProviderWireFormat,
    config: &LlmClientConfig,
) -> Result<Vec<RemoteModelInfo>, LlmError> {
    let endpoint = models_endpoint_url(wire_format, &config.base_url);
    let client = build_client(config)?;
    let mut headers = base_headers(config);
    if wire_format == ProviderWireFormat::AnthropicMessages {
        ensure_header(&mut headers, "anthropic-version", ANTHROPIC_API_VERSION);
    }

    let mut req = client
        .get(&endpoint)
        .header("accept", "application/json")
        .timeout(Duration::from_secs(
            config.connect_timeout_secs.clamp(5, 30),
        ));
    for (key, value) in &headers {
        req = req.header(key.as_str(), value.as_str());
    }

    let response = req
        .send()
        .await
        .map_err(|error| transport_error("fetch models", &endpoint, error))?;

    let status = response.status();
    if !status.is_success() {
        let retry_after_ms = parse_retry_after_ms(response.headers());
        let text = read_http_error_body(response, &endpoint).await;
        let truncated = utf8_prefix(&text, MAX_ERROR_BODY_CHARS);
        return Err(classify_error(status.as_u16(), retry_after_ms, truncated));
    }

    let body = response
        .bytes()
        .await
        .map_err(|error| transport_error("read models response", &endpoint, error))?;
    if body.len() > MAX_MODELS_LIST_BYTES {
        return Err(LlmError::stream_parse(format!(
            "models response exceeds {MAX_MODELS_LIST_BYTES} bytes"
        )));
    }

    let parsed: serde_json::Value = serde_json::from_slice(&body).map_err(|error| {
        LlmError::stream_parse(format!("invalid models JSON response: {error}"))
    })?;
    Ok(parse_models_payload(&parsed))
}

fn parse_models_payload(value: &serde_json::Value) -> Vec<RemoteModelInfo> {
    let items = if let Some(arr) = value.get("data").and_then(serde_json::Value::as_array) {
        arr.as_slice()
    } else if let Some(arr) = value.get("models").and_then(serde_json::Value::as_array) {
        arr.as_slice()
    } else if let Some(arr) = value.as_array() {
        arr.as_slice()
    } else {
        return Vec::new();
    };

    let mut deduped = BTreeMap::<String, RemoteModelInfo>::new();
    for item in items {
        if let Some(id_only) = item.as_str() {
            let trimmed = id_only.trim();
            if !trimmed.is_empty() {
                deduped
                    .entry(trimmed.to_string())
                    .or_insert_with(|| RemoteModelInfo {
                        id: trimmed.to_string(),
                        display_name: None,
                        owned_by: None,
                    });
            }
            continue;
        }

        let Some(obj) = item.as_object() else {
            continue;
        };
        let raw_id = obj
            .get("id")
            .or_else(|| obj.get("name"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let Some(id) = raw_id else {
            continue;
        };
        // Gemini /models 接口常返回 `models/gemini-...`
        let normalized_id = id.strip_prefix("models/").unwrap_or(id).trim();
        if normalized_id.is_empty() {
            continue;
        }

        let display_name = obj
            .get("display_name")
            .or_else(|| obj.get("displayName"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty() && *v != normalized_id)
            .map(str::to_string);
        let owned_by = obj
            .get("owned_by")
            .or_else(|| obj.get("ownedBy"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);

        deduped
            .entry(normalized_id.to_string())
            .or_insert_with(|| RemoteModelInfo {
                id: normalized_id.to_string(),
                display_name,
                owned_by,
            });
    }

    deduped.into_values().collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use astrcode_core::{
        config::ProviderAuthScheme,
        llm::{ProviderExtras, thinking::ThinkingConfig},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    fn test_client_config(base_url: String, auth_scheme: ProviderAuthScheme) -> LlmClientConfig {
        LlmClientConfig {
            base_url,
            api_key: "sk-test-token".to_string(),
            auth_scheme,
            connect_timeout_secs: 5,
            read_timeout_secs: 5,
            max_retries: 0,
            retry_base_delay_ms: 0,
            supports_strict_tool_use: false,
            extras: ProviderExtras::None,
            extra_headers: HashMap::new(),
            thinking: ThinkingConfig::default(),
            thinking_capability: None,
            thinking_configured: false,
        }
    }

    #[test]
    fn models_endpoint_url_handles_common_shapes() {
        assert_eq!(
            models_endpoint_url(
                ProviderWireFormat::OpenAiResponses,
                "https://api.openai.com/v1/"
            ),
            "https://api.openai.com/v1/models"
        );
        assert_eq!(
            models_endpoint_url(
                ProviderWireFormat::OpenAiChatCompletions,
                "https://api.deepseek.com"
            ),
            "https://api.deepseek.com/models"
        );
        assert_eq!(
            models_endpoint_url(
                ProviderWireFormat::OpenAiChatCompletions,
                "https://open.bigmodel.cn/api/coding/paas/v4/chat/completions"
            ),
            "https://open.bigmodel.cn/api/coding/paas/v4/models"
        );
        assert_eq!(
            models_endpoint_url(
                ProviderWireFormat::AnthropicMessages,
                "https://api.anthropic.com"
            ),
            "https://api.anthropic.com/v1/models"
        );
        assert_eq!(
            models_endpoint_url(
                ProviderWireFormat::AnthropicMessages,
                "https://api.anthropic.com/v1/messages"
            ),
            "https://api.anthropic.com/v1/models"
        );
        assert_eq!(
            models_endpoint_url(
                ProviderWireFormat::OpenAiChatCompletions,
                "https://proxy.example.com/v1/models"
            ),
            "https://proxy.example.com/v1/models"
        );
    }

    #[test]
    fn parse_models_payload_supports_openai_anthropic_and_gemini_shapes() {
        let openai = serde_json::json!({
            "object": "list",
            "data": [
                { "id": "gpt-4.1", "owned_by": "openai" },
                { "id": "gpt-4.1", "owned_by": "duplicate" },
                { "id": "deepseek-chat", "owned_by": "deepseek" }
            ]
        });
        assert_eq!(
            parse_models_payload(&openai),
            vec![
                RemoteModelInfo {
                    id: "deepseek-chat".to_string(),
                    display_name: None,
                    owned_by: Some("deepseek".to_string()),
                },
                RemoteModelInfo {
                    id: "gpt-4.1".to_string(),
                    display_name: None,
                    owned_by: Some("openai".to_string()),
                },
            ]
        );

        let wrapped = serde_json::json!({
            "models": [
                { "id": "claude-sonnet-4-6", "display_name": "Claude Sonnet 4.6" },
                { "name": "models/gemini-2.5-pro", "displayName": "Gemini 2.5 Pro" }
            ]
        });
        assert_eq!(
            parse_models_payload(&wrapped),
            vec![
                RemoteModelInfo {
                    id: "claude-sonnet-4-6".to_string(),
                    display_name: Some("Claude Sonnet 4.6".to_string()),
                    owned_by: None,
                },
                RemoteModelInfo {
                    id: "gemini-2.5-pro".to_string(),
                    display_name: Some("Gemini 2.5 Pro".to_string()),
                    owned_by: None,
                },
            ]
        );
    }

    #[tokio::test]
    async fn fetch_remote_models_sends_auth_and_anthropic_version_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let lower = req.to_ascii_lowercase();
                if idx == 0 {
                    assert!(req.starts_with("GET /v1/models "));
                    assert!(lower.contains("authorization: bearer sk-test-token"));
                } else {
                    assert!(req.starts_with("GET /v1/models "));
                    assert!(lower.contains("x-api-key: sk-test-token"));
                    assert!(lower.contains("anthropic-version: 2023-06-01"));
                }

                let body =
                    r#"{"data":[{"id":"claude-sonnet-4-6","display_name":"Claude Sonnet 4.6"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                     {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                socket.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let openai_cfg =
            test_client_config(format!("http://{addr}/v1"), ProviderAuthScheme::Bearer);
        let openai_models =
            fetch_remote_models(ProviderWireFormat::OpenAiChatCompletions, &openai_cfg)
                .await
                .unwrap();
        assert_eq!(openai_models.len(), 1);
        assert_eq!(openai_models[0].id, "claude-sonnet-4-6");

        let anthropic_cfg =
            test_client_config(format!("http://{addr}"), ProviderAuthScheme::XApiKey);
        let anthropic_models =
            fetch_remote_models(ProviderWireFormat::AnthropicMessages, &anthropic_cfg)
                .await
                .unwrap();
        assert_eq!(anthropic_models.len(), 1);
        assert_eq!(
            anthropic_models[0].display_name.as_deref(),
            Some("Claude Sonnet 4.6")
        );

        server.await.unwrap();
    }
}
