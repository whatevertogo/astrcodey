//! Anthropic Messages streaming transport.

use astrcode_core::llm::{LlmError, LlmEvent};
use tokio::sync::mpsc;

use super::{
    body::ANTHROPIC_API_VERSION,
    parser::{AnthropicStreamState, process_sse_line},
};
use crate::{
    common::{ConnectionSnapshot, ensure_header},
    wire::sse_transport::{SseStreamHandler, stream_sse_request},
};

#[derive(Default)]
struct AnthropicSseHandler {
    state: AnthropicStreamState,
    current_event_type: String,
}

impl SseStreamHandler for AnthropicSseHandler {
    fn on_line(
        &mut self,
        line: &str,
        tx: &mpsc::UnboundedSender<LlmEvent>,
        has_data_line: &mut bool,
    ) -> bool {
        process_sse_line(
            line,
            tx,
            &mut self.state,
            &mut self.current_event_type,
            has_data_line,
        )
    }

    fn has_started_tool_call(&self) -> bool {
        self.state.has_started_tool_call()
    }

    fn finish(&mut self, tx: &mpsc::UnboundedSender<LlmEvent>) {
        self.state.emit_pending_tool_completions(tx);
        if !self.state.sink.sent() && !tx.is_closed() {
            self.state.sink.emit(tx, "stop");
        }
    }
}

pub(crate) async fn stream_request(
    client: reqwest::Client,
    endpoint: String,
    snapshot: ConnectionSnapshot,
    body: serde_json::Value,
    tx: mpsc::UnboundedSender<LlmEvent>,
) -> Result<(), LlmError> {
    let mut headers = snapshot.headers;
    ensure_header(&mut headers, "anthropic-version", ANTHROPIC_API_VERSION);
    stream_sse_request(
        client,
        endpoint,
        headers,
        snapshot.retry,
        body,
        tx,
        AnthropicSseHandler::default,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::sse_transport::parse_sse_from_mock_server;

    #[tokio::test]
    async fn parse_stream_rejects_200_response_without_data_lines() {
        let result = parse_sse_from_mock_server(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n<html>gateway error page</html>".to_vec(),
            AnthropicSseHandler::default(),
        )
        .await;
        assert!(matches!(result.0, Err(LlmError::StreamParse { .. })));
    }

    #[tokio::test]
    async fn parse_stream_accepts_valid_sse_and_passes_through_stop_reason() {
        let (result, mut rx) = parse_sse_from_mock_server(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n\
event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                .to_vec(),
            AnthropicSseHandler::default(),
        )
        .await;
        assert!(result.is_ok());
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, LlmEvent::ContentDelta { delta } if delta == "hi"))
        );
        assert!(
            events.iter().any(
                |e| matches!(e, LlmEvent::Done { finish_reason } if finish_reason == "end_turn")
            )
        );
    }
}
