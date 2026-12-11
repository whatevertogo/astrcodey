//! 远端 `/models` 目录发现接口。
//!
//! 复⽤ [`crate::common`] 的连接、鉴权头构建和 HTTP 状态码分类逻辑，
//! 为配置工作台拉取 OpenAI 兼容与 Anthropic 上游可用模型列表。

use std::{
    collections::{BTreeMap, btree_map::Entry},
    time::Duration,
};

use astrcode_core::{
    config::ProviderWireFormat,
    llm::{LlmClientConfig, LlmError},
    types::utf8_prefix,
};

use crate::{
    common::{
        MAX_JSON_RESPONSE_BYTES, base_headers, build_client, classify_error,
        ends_with_version_segment, ensure_header, parse_retry_after_ms, read_bounded_response_body,
        read_http_error_body, transport_error,
    },
    wire::anthropic::body::ANTHROPIC_API_VERSION,
};

const MAX_MODELS_LIST_BYTES: usize = MAX_JSON_RESPONSE_BYTES;
const MAX_ERROR_BODY_CHARS: usize = 512;

/// 从上游 `/models` 端点解析出的单个模型元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteModelInfo {
    pub id: String,
    pub display_name: Option<String>,
    pub owned_by: Option<String>,
    /// 上游 `/models` 声明的输入/上下文窗口上限（tokens）。
    pub context_limit: Option<usize>,
    /// 上游 `/models` 声明的单次最大输出 token 上限。
    pub max_tokens: Option<u32>,
}

/// 根据 `wire_format` 和 `base_url` 推导远端 `/models` 请求 URL。
fn models_endpoint_url(wire_format: ProviderWireFormat, base_url: &str) -> String {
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

    let body =
        read_bounded_response_body(response, &endpoint, MAX_MODELS_LIST_BYTES, "models").await?;

    let parsed: serde_json::Value = serde_json::from_slice(&body).map_err(|error| {
        LlmError::stream_parse(format!("invalid models JSON response: {error}"))
    })?;
    Ok(parse_models_payload(&parsed))
}

fn normalize_model_id(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    // Gemini /models 接口常返回 `models/gemini-...`
    let normalized = trimmed.strip_prefix("models/").unwrap_or(trimmed).trim();
    (!normalized.is_empty()).then_some(normalized)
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

    let mut deduped = BTreeMap::<&str, RemoteModelInfo>::new();
    for item in items {
        if let Some(id_only) = item.as_str() {
            if let Some(normalized_id) = normalize_model_id(id_only) {
                deduped
                    .entry(normalized_id)
                    .or_insert_with(|| RemoteModelInfo {
                        id: normalized_id.to_string(),
                        display_name: None,
                        owned_by: None,
                        context_limit: None,
                        max_tokens: None,
                    });
            }
            continue;
        }

        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(normalized_id) = obj
            .get("id")
            .or_else(|| obj.get("name"))
            .and_then(serde_json::Value::as_str)
            .and_then(normalize_model_id)
        else {
            continue;
        };

        let Entry::Vacant(slot) = deduped.entry(normalized_id) else {
            continue;
        };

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

        let context_limit = extract_context_limit(obj);
        let max_tokens = extract_max_output_tokens(obj);

        slot.insert(RemoteModelInfo {
            id: normalized_id.to_string(),
            display_name,
            owned_by,
            context_limit,
            max_tokens,
        });
    }

    deduped.into_values().collect()
}

fn positive_usize(value: Option<&serde_json::Value>) -> Option<usize> {
    let raw = value?.as_u64()?;
    if raw == 0 {
        return None;
    }
    usize::try_from(raw).ok()
}

fn first_positive_usize(
    obj: &serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Option<usize> {
    keys.iter().find_map(|key| positive_usize(obj.get(*key)))
}

fn nested_positive_usize(
    obj: &serde_json::Map<String, serde_json::Value>,
    containers: &[&str],
    keys: &[&str],
) -> Option<usize> {
    containers.iter().find_map(|container| {
        let nested = obj.get(*container)?.as_object()?;
        first_positive_usize(nested, keys)
    })
}

fn extract_context_limit(obj: &serde_json::Map<String, serde_json::Value>) -> Option<usize> {
    // 兼容 Anthropic (`max_input_tokens`)、Gemini (`inputTokenLimit`)、DeepSeek
    // (`context_window`)、 OpenRouter (`context_length` / `top_provider.context_length`)、vLLM
    // (`max_model_len`) 及常见网关格式。
    first_positive_usize(
        obj,
        &[
            "max_input_tokens",
            "maxInputTokens",
            "input_token_limit",
            "inputTokenLimit",
            "context_length",
            "contextLength",
            "context_window",
            "contextWindow",
            "context_limit",
            "contextLimit",
            "max_context_length",
            "maxContextLength",
            "max_model_len",
            "maxModelLen",
        ],
    )
    .or_else(|| {
        nested_positive_usize(
            obj,
            &["limit", "limits"],
            &["input", "context", "context_length", "context_window"],
        )
    })
    .or_else(|| nested_positive_usize(obj, &["top_provider"], &["context_length"]))
}

fn extract_max_output_tokens(obj: &serde_json::Map<String, serde_json::Value>) -> Option<u32> {
    let raw = first_positive_usize(
        obj,
        &[
            "max_output_tokens",
            "maxOutputTokens",
            "max_completion_tokens",
            "maxCompletionTokens",
            "output_token_limit",
            "outputTokenLimit",
            "max_tokens",
            "maxTokens",
        ],
    )
    .or_else(|| {
        nested_positive_usize(
            obj,
            &["limit", "limits"],
            &["output", "max_output_tokens", "max_tokens"],
        )
    })
    .or_else(|| {
        nested_positive_usize(
            obj,
            &["top_provider"],
            &["max_completion_tokens", "max_output_tokens"],
        )
    })?;
    u32::try_from(raw).ok()
}

#[cfg(test)]
mod tests {
    use astrcode_core::config::ProviderAuthScheme;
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
            ..LlmClientConfig::default()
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
                {
                    "id": "deepseek-chat",
                    "owned_by": "deepseek",
                    "context_window": 128000,
                    "max_output_tokens": 8192
                }
            ]
        });
        assert_eq!(
            parse_models_payload(&openai),
            vec![
                RemoteModelInfo {
                    id: "deepseek-chat".to_string(),
                    display_name: None,
                    owned_by: Some("deepseek".to_string()),
                    context_limit: Some(128_000),
                    max_tokens: Some(8192),
                },
                RemoteModelInfo {
                    id: "gpt-4.1".to_string(),
                    display_name: None,
                    owned_by: Some("openai".to_string()),
                    context_limit: None,
                    max_tokens: None,
                },
            ]
        );

        let wrapped = serde_json::json!({
            "models": [
                {
                    "id": "claude-sonnet-4-6",
                    "display_name": "Claude Sonnet 4.6",
                    "max_input_tokens": 200000,
                    "max_tokens": 64000
                },
                {
                    "name": "models/gemini-2.5-pro",
                    "displayName": "Gemini 2.5 Pro",
                    "inputTokenLimit": 1048576,
                    "outputTokenLimit": 65536
                },
                {
                    "id": "openrouter/demo",
                    "context_length": 256000,
                    "top_provider": { "max_completion_tokens": 32768 }
                },
                {
                    "id": "local-vllm",
                    "max_model_len": 131072,
                    "limit": { "output": 16384 }
                }
            ]
        });
        assert_eq!(
            parse_models_payload(&wrapped),
            vec![
                RemoteModelInfo {
                    id: "claude-sonnet-4-6".to_string(),
                    display_name: Some("Claude Sonnet 4.6".to_string()),
                    owned_by: None,
                    context_limit: Some(200_000),
                    max_tokens: Some(64_000),
                },
                RemoteModelInfo {
                    id: "gemini-2.5-pro".to_string(),
                    display_name: Some("Gemini 2.5 Pro".to_string()),
                    owned_by: None,
                    context_limit: Some(1_048_576),
                    max_tokens: Some(65_536),
                },
                RemoteModelInfo {
                    id: "local-vllm".to_string(),
                    display_name: None,
                    owned_by: None,
                    context_limit: Some(131_072),
                    max_tokens: Some(16_384),
                },
                RemoteModelInfo {
                    id: "openrouter/demo".to_string(),
                    display_name: None,
                    owned_by: None,
                    context_limit: Some(256_000),
                    max_tokens: Some(32_768),
                },
            ]
        );

        let string_items = serde_json::json!([
            "models/gemini-2.5-pro",
            "gemini-2.5-pro",
            "models/",
            " models/gemini-2.5-flash "
        ]);
        assert_eq!(
            parse_models_payload(&string_items),
            vec![
                RemoteModelInfo {
                    id: "gemini-2.5-flash".to_string(),
                    display_name: None,
                    owned_by: None,
                    context_limit: None,
                    max_tokens: None,
                },
                RemoteModelInfo {
                    id: "gemini-2.5-pro".to_string(),
                    display_name: None,
                    owned_by: None,
                    context_limit: None,
                    max_tokens: None,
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

    #[tokio::test]
    async fn fetch_remote_models_rejects_oversized_response_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let declared_len = MAX_MODELS_LIST_BYTES + 1;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                 {declared_len}\r\nConnection: close\r\n\r\n"
            );
            let _ = socket.write_all(resp.as_bytes()).await;
        });

        let cfg = test_client_config(format!("http://{addr}/v1"), ProviderAuthScheme::Bearer);
        let err = fetch_remote_models(ProviderWireFormat::OpenAiChatCompletions, &cfg)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("models response exceeds"));
        server.await.unwrap();
    }
}
