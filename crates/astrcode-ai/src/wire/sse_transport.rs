//! Shared SSE streaming transport driver for wire implementations.

use astrcode_core::llm::{LlmError, LlmEvent};
use tokio::sync::mpsc;

use crate::{
    common::{
        HttpPostRequest, StreamAttemptError, StreamReplaySafety, consume_sse_lines, ensure_header,
    },
    retry::RetryPolicy,
};

pub(crate) trait SseStreamHandler {
    fn on_line(
        &mut self,
        line: &str,
        tx: &mpsc::UnboundedSender<LlmEvent>,
        has_data_line: &mut bool,
    ) -> bool;

    fn is_replay_safe(&self) -> bool;

    fn finish(&mut self, tx: &mpsc::UnboundedSender<LlmEvent>);
}

pub(crate) async fn stream_sse_request<H, F>(
    client: reqwest::Client,
    endpoint: String,
    mut headers: Vec<(String, String)>,
    retry: RetryPolicy,
    body: bytes::Bytes,
    tx: mpsc::UnboundedSender<LlmEvent>,
    make_handler: F,
) -> Result<(), LlmError>
where
    F: Fn() -> H,
    H: SseStreamHandler,
{
    ensure_header(&mut headers, "Accept", "text/event-stream");

    HttpPostRequest {
        client,
        endpoint,
        headers,
        body,
        retry,
    }
    .run(&tx, |response| {
        let handler = make_handler();
        parse_sse_response(response, handler, &tx)
    })
    .await
}

pub(crate) async fn parse_sse_response<H: SseStreamHandler>(
    response: reqwest::Response,
    mut handler: H,
    tx: &mpsc::UnboundedSender<LlmEvent>,
) -> Result<(), StreamAttemptError> {
    let mut has_data_line = false;
    let mut replay_safety = StreamReplaySafety::Replayable;
    let completed = consume_sse_lines(response, tx, |line| {
        let keep_reading = handler.on_line(line, tx, &mut has_data_line);
        if !handler.is_replay_safe() {
            replay_safety = StreamReplaySafety::NotReplayable;
        }
        keep_reading
    })
    .await
    .map_err(|error| StreamAttemptError {
        error,
        replay_safety,
    })?;

    // 接收端关闭或回调主动停止 → 不再补发收尾事件。
    let Some(summary) = completed else {
        return Ok(());
    };
    summary
        .require_data_lines(has_data_line)
        .map_err(StreamAttemptError::not_replayable)?;
    if !tx.is_closed() {
        handler.finish(tx);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) async fn parse_sse_from_mock_server<H: SseStreamHandler>(
    body: Vec<u8>,
    handler: H,
) -> (Result<(), LlmError>, mpsc::UnboundedReceiver<LlmEvent>) {
    let server = crate::common::ScriptedLlmServer::spawn(vec![body]).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = client
        .post(server.base_url())
        .body("{}")
        .send()
        .await
        .unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let result = parse_sse_response(response, handler, &tx)
        .await
        .map_err(|err| err.error);
    server.assert_consumed();
    (result, rx)
}
