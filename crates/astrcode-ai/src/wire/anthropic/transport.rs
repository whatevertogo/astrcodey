//! Anthropic Messages streaming transport.

use astrcode_core::llm::{LlmError, LlmEvent};
use tokio::sync::mpsc;

use super::parser::{AnthropicStreamState, emit_anthropic_token_usage, process_sse_line};
use crate::{
    common::ConnectionSnapshot,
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

    fn is_replay_safe(&self) -> bool {
        !self.state.has_started_tool_call() && !self.state.sink.sent()
    }

    fn finish(&mut self, tx: &mpsc::UnboundedSender<LlmEvent>) {
        if !self.state.emit_pending_tool_completions(tx) {
            return;
        }
        if !self.state.sink.sent()
            && !tx.is_closed()
            && emit_anthropic_token_usage(tx, &mut self.state)
        {
            self.state.sink.emit(tx, "stop");
        }
    }
}

pub(crate) async fn stream_request(
    client: reqwest::Client,
    endpoint: String,
    snapshot: ConnectionSnapshot,
    body: bytes::Bytes,
    tx: mpsc::UnboundedSender<LlmEvent>,
) -> Result<(), LlmError> {
    stream_sse_request(
        client,
        endpoint,
        snapshot.headers,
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

    #[tokio::test]
    async fn finish_flushes_accumulated_usage_on_eof_when_message_stop_is_missing() {
        let (result, mut rx) = parse_sse_from_mock_server(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":42,\"output_tokens\":1}}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":null},\"usage\":{\"output_tokens\":7}}\n\n"
                .to_vec(),
            AnthropicSseHandler::default(),
        )
        .await;
        assert!(result.is_ok());
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            matches!(
                events.as_slice(),
                [
                    LlmEvent::ContentDelta { delta },
                    LlmEvent::Usage { usage },
                    LlmEvent::Done { finish_reason },
                ] if delta == "hi"
                    && usage.input_tokens == Some(42)
                    && usage.output_tokens == Some(7)
                    && finish_reason == "stop"
            ),
            "unexpected events: {events:?}"
        );
    }

    #[tokio::test]
    async fn stream_does_not_replay_after_done_event_was_emitted() {
        use std::sync::atomic::Ordering;

        let (addr, requests) = crate::common::spawn_test_server(|_| {
            // 在发出 message_delta (stop_reason -> Done) 后模拟提前断连（声明超大 Content-Length）。
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 10000\r\n\r\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n"
                .to_vec()
        })
        .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let retry = crate::retry::RetryPolicy {
            base_delay_ms: 1,
            max_delay_ms: 10,
            ..crate::retry::RetryPolicy::default()
        };

        let result = stream_sse_request(
            client,
            addr,
            Vec::new(),
            retry,
            bytes::Bytes::from_static(b"{}"),
            tx,
            AnthropicSseHandler::default,
        )
        .await;
        assert!(matches!(result, Err(LlmError::Transport { .. })));
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "已发出 Done 后连接断开绝不应重放整轮请求"
        );
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(matches!(
            events.as_slice(),
            [LlmEvent::Done { finish_reason }] if finish_reason == "end_turn"
        ));
    }
}
