//! Anthropic Messages API provider.
//!
//! 厂商 wire DTO、SSE 事件状态机与字节流传输都封装在 [`crate::wire::anthropic`] 内部，
//! 本模块只暴露 provider 并连接配置/模型状态——结构与 [`crate::providers::openai`] 对称。

use std::sync::Arc;

use astrcode_core::{config::provider_catalog::url_host, llm::*, tool::ToolDefinition};
use tokio::sync::mpsc;

use crate::{
    common::{
        ConnectionSnapshot, HttpPostRequest, append_comma_header, build_client, ensure_header,
        spawn_stream_task,
    },
    strict_tools::{StrictToolProvider, prepare_strict_tools_arc},
    wire::anthropic as anthropic_wire,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnthropicDeferredToolsSupport {
    Unsupported,
    /// 官方 Anthropic Messages API（Claude 4.5+）：发送 `defer_loading` + `tool_reference` + beta
    /// 头。
    AnthropicBeta,
    /// DeepSeek 官方 Anthropic Messages API（`deepseek-flash`）：原生支持 `defer_loading` +
    /// `tool_reference`。
    Native,
}

fn resolve_deferred_tools_support(base_url: &str, model_id: &str) -> AnthropicDeferredToolsSupport {
    let Some(host) = url_host(base_url) else {
        return AnthropicDeferredToolsSupport::Unsupported;
    };
    if host.eq_ignore_ascii_case("api.anthropic.com") && is_claude_4_5_or_newer(model_id) {
        AnthropicDeferredToolsSupport::AnthropicBeta
    } else if host.eq_ignore_ascii_case("api.deepseek.com") && is_deepseek_flash(model_id) {
        AnthropicDeferredToolsSupport::Native
    } else {
        AnthropicDeferredToolsSupport::Unsupported
    }
}

fn parse_major_version(part: &str) -> Option<u32> {
    let digits = part.strip_prefix(['v', 'V']).unwrap_or(part);
    parse_short_version_number(digits)
}

fn parse_short_version_number(part: &str) -> Option<u32> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse::<u32>().ok().filter(|n| *n < 100)
}

fn is_claude_4_5_or_newer(model_id: &str) -> bool {
    let mut parts = model_id.split(['-', '.', '_', '/', ':']);
    if !parts.any(|part| part.eq_ignore_ascii_case("claude")) {
        return false;
    }
    let Some(major) = parts.find_map(parse_major_version) else {
        return false;
    };
    if major > 4 {
        return true;
    }
    if major < 4 {
        return false;
    }
    // 跳过 8 位日期后缀（如 `claude-sonnet-4-20250514`），只把两位以内数字视作次版本号。
    let minor = parts
        .next()
        .and_then(parse_short_version_number)
        .unwrap_or(0);
    minor >= 5
}

fn is_deepseek_flash(model_id: &str) -> bool {
    let bytes = model_id.as_bytes();
    bytes
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"deepseek-"))
        && bytes
            .windows(5)
            .any(|window| window.eq_ignore_ascii_case(b"flash"))
}

pub(crate) struct AnthropicProvider {
    config: LlmClientConfig,
    model_id: String,
    model_limits_val: ModelLimits,
    client: reqwest::Client,
    endpoint: String,
    count_tokens_endpoint: String,
    base_snapshot: ConnectionSnapshot,
    deferred_tools_support: AnthropicDeferredToolsSupport,
}

impl AnthropicProvider {
    pub(crate) fn new(
        config: LlmClientConfig,
        model_id: String,
        max_tokens: u32,
        context_limit: usize,
    ) -> Result<Self, LlmError> {
        let client = build_client(&config)?;
        let endpoint = anthropic_wire::endpoint_url(&config.base_url);
        let count_tokens_endpoint = anthropic_wire::count_tokens_endpoint(&config.base_url);
        let mut base_snapshot = ConnectionSnapshot::from_config(&config);
        ensure_header(
            &mut base_snapshot.headers,
            "anthropic-version",
            anthropic_wire::body::ANTHROPIC_API_VERSION,
        );
        let deferred_tools_support = resolve_deferred_tools_support(&config.base_url, &model_id);
        Ok(Self {
            config,
            model_id,
            model_limits_val: ModelLimits {
                max_input_tokens: context_limit,
                max_output_tokens: max_tokens as usize,
            },
            client,
            endpoint,
            count_tokens_endpoint,
            base_snapshot,
            deferred_tools_support,
        })
    }

    fn wire_config(
        &self,
        max_output_tokens: Option<usize>,
        cache_policy: LlmCachePolicy,
    ) -> anthropic_wire::AnthropicRequestConfig<'_> {
        anthropic_wire::AnthropicRequestConfig {
            model_id: &self.model_id,
            max_output_tokens: self
                .model_limits_val
                .effective_output_cap(max_output_tokens),
            supports_strict_tool_use: self.config.supports_strict_tool_use,
            prompt_cache_retention: self.config.prompt_cache_retention(),
            cache_policy,
            thinking: &self.config.thinking,
            thinking_capability: self.config.effective_thinking_capability(),
        }
    }

    fn build_request_body(
        &self,
        messages: &[Arc<LlmMessage>],
        tools: &[ToolDefinition],
        deferred_tools: &[ToolDefinition],
        max_output_tokens: Option<usize>,
        cache_policy: LlmCachePolicy,
        stream: bool,
    ) -> Result<bytes::Bytes, LlmError> {
        let effective_deferred = if self.supports_native_deferred_tools() {
            deferred_tools
        } else {
            &[]
        };
        anthropic_wire::build_request_body(
            self.wire_config(max_output_tokens, cache_policy),
            messages,
            tools,
            effective_deferred,
            stream,
        )
    }

    fn build_count_tokens_body(
        &self,
        messages: &[Arc<LlmMessage>],
        tools: &[ToolDefinition],
    ) -> Result<bytes::Bytes, LlmError> {
        anthropic_wire::build_count_tokens_body(
            self.wire_config(None, LlmCachePolicy::FullConversation),
            messages,
            tools,
        )
    }
}

#[async_trait::async_trait]
impl LlmProvider for AnthropicProvider {
    async fn generate_request(
        &self,
        request: LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        let (tx, rx) = mpsc::unbounded_channel();
        let LlmRequest {
            messages,
            tools,
            deferred_tools,
            max_output_tokens,
            cache_policy,
        } = request;
        let (tools, deferred_tools) = if self.supports_native_deferred_tools() {
            crate::strict_tools::prepare_anthropic_strict_tools_split_arc(
                &tools,
                &deferred_tools,
                self.config.supports_strict_tool_use,
            )?
        } else {
            (
                prepare_strict_tools_arc(
                    &tools,
                    self.config.supports_strict_tool_use,
                    StrictToolProvider::Anthropic,
                )?,
                Arc::from([]),
            )
        };
        let request_body = self.build_request_body(
            &messages,
            &tools,
            &deferred_tools,
            max_output_tokens,
            cache_policy,
            true,
        )?;
        let endpoint = self.endpoint.clone();
        let client = self.client.clone();
        let mut snapshot = self.base_snapshot.clone();
        if self.deferred_tools_support == AnthropicDeferredToolsSupport::AnthropicBeta
            && !tools.is_empty()
            && !deferred_tools.is_empty()
        {
            append_comma_header(
                &mut snapshot.headers,
                "anthropic-beta",
                anthropic_wire::body::ANTHROPIC_ADVANCED_TOOL_USE_BETA,
            );
        }

        let tx_stream = tx.clone();
        spawn_stream_task(
            tx,
            anthropic_wire::transport::stream_request(
                client,
                endpoint,
                snapshot,
                request_body,
                tx_stream,
            ),
        );

        Ok(rx)
    }

    async fn count_input_tokens(
        &self,
        messages: Vec<Arc<LlmMessage>>,
        tools: Arc<[ToolDefinition]>,
    ) -> Result<ProviderInputTokenCount, LlmError> {
        let tools = prepare_strict_tools_arc(
            &tools,
            self.config.supports_strict_tool_use,
            StrictToolProvider::Anthropic,
        )?;
        let snapshot = self.base_snapshot.clone();
        let value = HttpPostRequest {
            client: self.client.clone(),
            endpoint: self.count_tokens_endpoint.clone(),
            headers: snapshot.headers,
            body: self.build_count_tokens_body(&messages, &tools)?,
            retry: snapshot.retry,
        }
        .json()
        .await?;
        let input_tokens = value
            .get("input_tokens")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| {
                LlmError::stream_parse(format!(
                    "Anthropic count_tokens response missing input_tokens: {value}"
                ))
            })?;
        Ok(ProviderInputTokenCount::provider_count(input_tokens))
    }

    fn minimum_output_tokens(&self) -> usize {
        use astrcode_core::llm::thinking::ThinkingWireMapping;

        let uses_budget_thinking = self.config.thinking.enabled
            && self
                .config
                .effective_thinking_capability()
                .is_some_and(|capability| {
                    capability.wire_mapping == ThinkingWireMapping::AnthropicBudget
                });
        if uses_budget_thinking {
            return self
                .config
                .thinking
                .budget_tokens
                .map_or(1, |budget| budget as usize + 1);
        }
        1
    }

    fn supports_native_deferred_tools(&self) -> bool {
        self.deferred_tools_support != AnthropicDeferredToolsSupport::Unsupported
    }

    fn model_limits(&self) -> ModelLimits {
        self.model_limits_val.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{ScriptedLlmServer, http_json_response};

    #[tokio::test]
    async fn generate_rejects_invalid_strict_schema_before_transport() {
        let provider = AnthropicProvider::new(
            LlmClientConfig {
                base_url: "https://api.anthropic.com/v1".into(),
                supports_strict_tool_use: true,
                ..LlmClientConfig::default()
            },
            "claude-test".into(),
            1024,
            8192,
        )
        .unwrap();
        let body: serde_json::Value = serde_json::from_slice(
            &provider
                .build_request_body(
                    &[Arc::new(LlmMessage::user("hi"))],
                    &[],
                    &[],
                    Some(123),
                    LlmCachePolicy::FullConversation,
                    true,
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["max_tokens"], 123);

        let invalid = ToolDefinition {
            name: "bounded".into(),
            description: String::new(),
            parameters: serde_json::json!({"type": "string"}),
            strict: true,
            origin: astrcode_core::tool::ToolOrigin::Bundled,
        };

        let result = provider
            .generate_request(LlmRequest::new(
                vec![Arc::new(LlmMessage::user("hi"))],
                vec![invalid],
            ))
            .await;

        assert!(matches!(
            result,
            Err(LlmError::Unsupported { message })
                if message.contains("strict tool `bounded` schema at `$`")
        ));
    }

    fn count_tokens_provider(base_url: String) -> AnthropicProvider {
        AnthropicProvider::new(
            LlmClientConfig {
                base_url,
                max_retries: 1,
                retry_base_delay_ms: 1,
                ..LlmClientConfig::default()
            },
            "claude-test".into(),
            1024,
            8192,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn count_input_tokens_parses_provider_response() {
        let server =
            ScriptedLlmServer::spawn(vec![http_json_response(r#"{"input_tokens":17}"#)]).await;
        let provider = count_tokens_provider(server.base_url().into());

        let count = provider
            .count_input_tokens(vec![Arc::new(LlmMessage::user("hi"))], Arc::from([]))
            .await
            .unwrap();

        assert_eq!(count.input_tokens, 17);
        server.assert_consumed();
    }

    #[tokio::test]
    async fn count_input_tokens_rejects_response_missing_input_tokens() {
        let server =
            ScriptedLlmServer::spawn(vec![http_json_response(r#"{"output_tokens":3}"#)]).await;
        let provider = count_tokens_provider(server.base_url().into());

        let result = provider
            .count_input_tokens(vec![Arc::new(LlmMessage::user("hi"))], Arc::from([]))
            .await;

        assert!(matches!(result, Err(LlmError::StreamParse { .. })));
        server.assert_consumed();
    }

    #[test]
    fn minimum_output_tokens_respects_effective_thinking_capability() {
        use astrcode_core::llm::thinking::{
            ThinkingCapability, ThinkingConfig, ThinkingWireMapping,
        };

        let make_provider = |thinking_configured: bool| {
            AnthropicProvider::new(
                LlmClientConfig {
                    thinking: ThinkingConfig {
                        enabled: true,
                        effort: None,
                        budget_tokens: Some(4096),
                    },
                    thinking_capability: Some(ThinkingCapability {
                        wire_mapping: ThinkingWireMapping::AnthropicBudget,
                        allowed_effort: None,
                        budget_min: Some(1024),
                        budget_max: Some(64000),
                        can_disable: true,
                    }),
                    thinking_configured,
                    ..LlmClientConfig::default()
                },
                "claude-test".into(),
                8192,
                200_000,
            )
            .unwrap()
        };

        assert_eq!(make_provider(false).minimum_output_tokens(), 1);
        assert_eq!(make_provider(true).minimum_output_tokens(), 4097);
    }

    #[test]
    fn deferred_tools_support_matrix_only_enables_verified_endpoints_and_models() {
        let cases = [
            (
                "https://api.anthropic.com/v1",
                "claude-sonnet-4-5-20250929",
                AnthropicDeferredToolsSupport::AnthropicBeta,
            ),
            (
                "https://api.anthropic.com/v1",
                "claude-opus-4-6",
                AnthropicDeferredToolsSupport::AnthropicBeta,
            ),
            (
                "https://api.anthropic.com/v1",
                "claude-sonnet-4-20250514",
                AnthropicDeferredToolsSupport::Unsupported,
            ),
            (
                "https://api.anthropic.com/v1",
                "claude-opus-4-1-20250805",
                AnthropicDeferredToolsSupport::Unsupported,
            ),
            (
                "https://api.anthropic.com/v1",
                "claude-3-7-sonnet-20250219",
                AnthropicDeferredToolsSupport::Unsupported,
            ),
            (
                "https://api.anthropic.com/v1",
                "claude-v3-5",
                AnthropicDeferredToolsSupport::Unsupported,
            ),
            (
                "https://api.anthropic.com/v1",
                "claude-v3-7",
                AnthropicDeferredToolsSupport::Unsupported,
            ),
            (
                "https://api.anthropic.com/v1",
                "claude-sonnet-v3-5",
                AnthropicDeferredToolsSupport::Unsupported,
            ),
            (
                "https://api.anthropic.com/v1",
                "claude-v4-5",
                AnthropicDeferredToolsSupport::AnthropicBeta,
            ),
            (
                "https://api.anthropic.com/v1",
                "claude-sonnet-4-v5",
                AnthropicDeferredToolsSupport::Unsupported,
            ),
            (
                "https://api.anthropic.com/v1",
                "claude-20250514",
                AnthropicDeferredToolsSupport::Unsupported,
            ),
            (
                "https://api.deepseek.com/anthropic",
                "deepseek-flash",
                AnthropicDeferredToolsSupport::Native,
            ),
            (
                "https://api.deepseek.com/anthropic",
                "deepseek-v4-flash",
                AnthropicDeferredToolsSupport::Native,
            ),
            (
                "https://api.deepseek.com/anthropic",
                "deepseek-v4-pro",
                AnthropicDeferredToolsSupport::Unsupported,
            ),
            (
                "https://proxy.example.com/v1",
                "claude-opus-4-6",
                AnthropicDeferredToolsSupport::Unsupported,
            ),
        ];
        for (base_url, model_id, expected) in cases {
            assert_eq!(
                resolve_deferred_tools_support(base_url, model_id),
                expected,
                "{base_url} / {model_id}"
            );
        }
    }

    #[test]
    fn anthropic_strict_budget_is_shared_across_eager_and_deferred_and_unsupported_omits_deferred()
    {
        let make_tool = |name: String| ToolDefinition {
            name,
            description: "desc".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "x": { "type": "string" } },
                "required": ["x"],
                "additionalProperties": false
            }),
            strict: true,
            origin: astrcode_core::tool::ToolOrigin::Bundled,
        };
        let eager: Vec<_> = (0..15).map(|i| make_tool(format!("eager_{i}"))).collect();
        let deferred: Vec<_> = (0..10)
            .map(|i| make_tool(format!("deferred_{i}")))
            .collect();

        let (prepared_eager, prepared_deferred) =
            crate::strict_tools::prepare_anthropic_strict_tools_split(&eager, &deferred, true)
                .unwrap();
        let eager_strict = prepared_eager.iter().filter(|t| t.strict).count();
        let deferred_strict = prepared_deferred.iter().filter(|t| t.strict).count();
        assert_eq!(eager_strict, 15);
        assert_eq!(deferred_strict, 5);
        assert_eq!(eager_strict + deferred_strict, 20);

        let unsupported_provider = AnthropicProvider::new(
            LlmClientConfig {
                base_url: "https://proxy.example.com/v1".into(),
                ..LlmClientConfig::default()
            },
            "claude-opus-4-6".into(),
            4096,
            200_000,
        )
        .unwrap();
        let body = unsupported_provider
            .build_request_body(
                &[Arc::new(LlmMessage::user("hi"))],
                &eager[..1],
                &deferred[..1],
                None,
                LlmCachePolicy::FullConversation,
                true,
            )
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let serialized_tools = parsed["tools"].as_array().unwrap();
        assert_eq!(serialized_tools.len(), 1);
        assert!(serialized_tools[0].get("defer_loading").is_none());
    }

    #[test]
    fn base_snapshot_includes_anthropic_version_once_and_respects_custom_override() {
        let default_provider = AnthropicProvider::new(
            LlmClientConfig::default(),
            "claude-opus-4-6".into(),
            4096,
            200_000,
        )
        .unwrap();
        let default_versions: Vec<_> = default_provider
            .base_snapshot
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("anthropic-version"))
            .collect();
        assert_eq!(default_versions.len(), 1);
        assert_eq!(
            default_versions[0].1,
            anthropic_wire::body::ANTHROPIC_API_VERSION
        );

        let mut custom_cfg = LlmClientConfig::default();
        custom_cfg
            .extra_headers
            .insert("Anthropic-Version".into(), "2024-01-01".into());
        let custom_provider =
            AnthropicProvider::new(custom_cfg, "claude-opus-4-6".into(), 4096, 200_000).unwrap();
        let custom_versions: Vec<_> = custom_provider
            .base_snapshot
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("anthropic-version"))
            .collect();
        assert_eq!(custom_versions.len(), 1);
        assert_eq!(custom_versions[0].1, "2024-01-01");
    }
}
