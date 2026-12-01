//! astrcode-ai：LLM 提供商抽象层。
//!
//! 支持 OpenAI 兼容与 Anthropic 的 API 客户端。
//! 提供 SSE 流式响应、指数退避重试、多字节安全 UTF-8 解码，
//! 以及将厂商 wire stream 规范化为 [`astrcode_core::llm::LlmEvent`] 的 provider。

mod common;
mod models_list;
mod provider_catalog;
mod providers;
mod retry;
mod stream_decoder;
mod strict_tools;
mod tool_result_wire;
mod wire;

use std::sync::Arc;

use astrcode_core::{
    config::ProviderWireFormat,
    llm::{LlmClientConfig, LlmError, LlmProvider},
};
pub use models_list::{RemoteModelInfo, fetch_remote_models, models_endpoint_url};
pub use strict_tools::{StrictToolProvider, prepare_strict_tools};

/// 根据显式 wire format、连接配置和模型创建 LLM provider。
pub fn create_provider(
    provider_kind: &str,
    wire_format: ProviderWireFormat,
    config: LlmClientConfig,
    model_id: String,
    max_tokens: u32,
    context_limit: usize,
) -> Result<Arc<dyn LlmProvider>, LlmError> {
    provider_catalog::build_provider(
        provider_kind,
        wire_format,
        config,
        model_id,
        max_tokens,
        context_limit,
    )
}
