//! OpenAI-compatible streaming transport.

use astrcode_core::llm::{LlmError, LlmEvent};
use tokio::sync::mpsc;

use super::{
    OpenAiApiMode,
    parser::{StandardAccumulator, emit_done_once, process_sse_line},
};
use crate::{
    common::ConnectionSnapshot,
    wire::sse_transport::{SseStreamHandler, stream_sse_request},
};

struct OpenAiSseHandler {
    accumulator: StandardAccumulator,
    api_mode: OpenAiApiMode,
}

impl OpenAiSseHandler {
    fn new(api_mode: OpenAiApiMode) -> Self {
        Self {
            accumulator: StandardAccumulator::default(),
            api_mode,
        }
    }
}

impl SseStreamHandler for OpenAiSseHandler {
    fn on_line(
        &mut self,
        line: &str,
        tx: &mpsc::UnboundedSender<LlmEvent>,
        has_data_line: &mut bool,
    ) -> bool {
        if line.trim().starts_with("data:") {
            *has_data_line = true;
        }
        process_sse_line(line, &mut self.accumulator, self.api_mode, tx);
        !tx.is_closed()
    }

    fn has_started_tool_call(&self) -> bool {
        self.accumulator.has_started_tool_call()
    }

    fn finish(&mut self, tx: &mpsc::UnboundedSender<LlmEvent>) {
        if !self.accumulator.done_sent() {
            emit_done_once(&mut self.accumulator, tx);
        }
    }
}

pub(crate) async fn stream_request(
    client: reqwest::Client,
    endpoint: String,
    snapshot: ConnectionSnapshot,
    body: serde_json::Value,
    api_mode: OpenAiApiMode,
    tx: mpsc::UnboundedSender<LlmEvent>,
) -> Result<(), LlmError> {
    stream_sse_request(
        client,
        endpoint,
        snapshot.headers,
        snapshot.retry,
        body,
        tx,
        move || OpenAiSseHandler::new(api_mode),
    )
    .await
}

#[cfg(test)]
mod tests {
    use astrcode_core::llm::{LlmError, LlmEvent};

    use super::*;
    use crate::wire::sse_transport::parse_sse_from_mock_server;

    #[tokio::test]
    async fn parse_stream_rejects_200_response_without_data_lines() {
        let result = parse_sse_from_mock_server(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n<html>gateway error page</html>".to_vec(),
            OpenAiSseHandler::new(OpenAiApiMode::Responses),
        )
        .await;
        assert!(matches!(result.0, Err(LlmError::StreamParse { .. })));
    }

    #[tokio::test]
    async fn parse_stream_accepts_valid_sse() {
        let (result, mut rx) = parse_sse_from_mock_server(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\ndata: [DONE]\n\n".to_vec(),
            OpenAiSseHandler::new(OpenAiApiMode::Responses),
        )
        .await;
        assert!(result.is_ok());
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, LlmEvent::ContentDelta { delta } if delta == "hi"))
        );
        assert!(events.iter().any(|e| matches!(e, LlmEvent::Done { .. })));
    }
}
