//! Shared SSE streaming transport driver for wire implementations.

use std::sync::atomic::{AtomicBool, Ordering};

use astrcode_core::llm::{LlmError, LlmEvent};
use tokio::sync::mpsc;

use crate::{
    common::{HttpPostRequest, consume_sse_lines, ensure_header},
    retry::RetryPolicy,
};

pub(crate) trait SseStreamHandler {
    fn on_line(
        &mut self,
        line: &str,
        tx: &mpsc::UnboundedSender<LlmEvent>,
        has_data_line: &mut bool,
    ) -> bool;

    fn has_started_tool_call(&self) -> bool;

    fn finish(&mut self, tx: &mpsc::UnboundedSender<LlmEvent>);
}

pub(crate) async fn stream_sse_request<H, F>(
    client: reqwest::Client,
    endpoint: String,
    mut headers: Vec<(String, String)>,
    retry: RetryPolicy,
    body: serde_json::Value,
    tx: mpsc::UnboundedSender<LlmEvent>,
    make_handler: F,
) -> Result<(), LlmError>
where
    F: Fn() -> H,
    H: SseStreamHandler,
{
    ensure_header(&mut headers, "Accept", "text/event-stream");
    let stream_started = AtomicBool::new(false);
    let stream_replay_safe = AtomicBool::new(true);

    HttpPostRequest {
        client,
        endpoint,
        headers,
        body,
        retry,
    }
    .run(&stream_started, &stream_replay_safe, &tx, |response| {
        let handler = make_handler();
        parse_sse_response(response, handler, &tx, &stream_started, &stream_replay_safe)
    })
    .await
}

pub(crate) async fn parse_sse_response<H: SseStreamHandler>(
    response: reqwest::Response,
    mut handler: H,
    tx: &mpsc::UnboundedSender<LlmEvent>,
    stream_started: &AtomicBool,
    stream_replay_safe: &AtomicBool,
) -> Result<(), LlmError> {
    let mut has_data_line = false;
    let completed = consume_sse_lines(response, tx, |line| {
        stream_started.store(true, Ordering::SeqCst);
        let keep_reading = handler.on_line(line, tx, &mut has_data_line);
        if handler.has_started_tool_call() {
            stream_replay_safe.store(false, Ordering::SeqCst);
        }
        keep_reading
    })
    .await?;

    // 接收端关闭或回调主动停止 → 不再补发收尾事件。
    let Some(summary) = completed else {
        return Ok(());
    };
    summary.require_data_lines(has_data_line)?;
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
    let client = reqwest::Client::new();
    let response = client
        .post(server.base_url())
        .body("{}")
        .send()
        .await
        .unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let stream_started = AtomicBool::new(false);
    let stream_replay_safe = AtomicBool::new(true);
    let result =
        parse_sse_response(response, handler, &tx, &stream_started, &stream_replay_safe).await;
    server.assert_consumed();
    (result, rx)
}
