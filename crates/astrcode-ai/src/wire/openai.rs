//! OpenAI-compatible wire implementation.
//!
//! `body` owns JSON request construction and endpoints, `parser` owns SSE event
//! state machines, and `transport` owns response byte decoding. Provider
//! wrappers stay thin and only connect config/model state to these pieces.

mod body;
mod parser;
mod serialization;
pub(crate) mod transport;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenAiApiMode {
    ChatCompletions,
    Responses,
}

pub(crate) use body::{
    OpenAiRequestConfig, build_input_token_count_body, build_request_body, endpoint_url,
    input_tokens_endpoint,
};
