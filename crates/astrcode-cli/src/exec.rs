//! 无头执行模式 —— 单次提示执行（进程内直连 `SessionCommandService` + `RuntimeEventBus`）。
//!
//! 该模块实现了 CLI 的 `exec` 子命令，用于在不需要交互式 TUI 的情况下
//! 一次性提交提示并输出结果。支持纯文本和 JSONL 两种输出格式。

use std::io::Write;

use astrcode_core::{
    event::{DurableEventPayload, Event, EventPayload, LiveEventPayload},
    types::SessionId,
    user_input::UserInput,
};
use astrcode_runtime::{BootstrapOptions, RuntimeNotification};
use thiserror::Error;

use crate::transport::{ClientError, InProcessRuntime, RuntimeStreamEvent, StreamError};

#[derive(Debug, Error)]
pub(crate) enum ExecError {
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error(transparent)]
    Stream(#[from] StreamError),
    #[error("exec timed out after {0}s")]
    Timeout(u64),
    #[error("write stdout: {0}")]
    WriteStdout(#[from] std::io::Error),
    #[error("serialize jsonl: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("{0}")]
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NotificationAction {
    Continue,
    Finish,
    Fail(String),
}

enum NotificationKind<'a> {
    AssistantTextDelta(&'a str),
    TurnEnded,
    Error(&'a str),
    Ignore,
}

fn write_jsonl_event(event: &Event, out: &mut impl Write) -> Result<(), ExecError> {
    serde_json::to_writer(
        &mut *out,
        &serde_json::json!({ "event": "event", "data": event }),
    )?;
    writeln!(out)?;
    Ok(())
}

fn write_jsonl_error(message: &str, out: &mut impl Write) -> Result<(), ExecError> {
    serde_json::to_writer(
        &mut *out,
        &serde_json::json!({ "event": "error", "data": { "message": message } }),
    )?;
    writeln!(out)?;
    Ok(())
}

/// 执行单次提示并等待响应完成。
pub(crate) async fn run(
    prompt: &str,
    jsonl: bool,
    timeout_secs: u64,
    bootstrap_opts: BootstrapOptions,
) -> Result<(), ExecError> {
    let runtime = InProcessRuntime::start_with(bootstrap_opts);
    let result = run_prompt(&runtime, prompt, jsonl, timeout_secs).await;
    runtime.shutdown().await;
    result
}

async fn run_prompt(
    runtime: &InProcessRuntime,
    prompt: &str,
    jsonl: bool,
    timeout_secs: u64,
) -> Result<(), ExecError> {
    let mut stream = runtime.subscribe_events();
    let commands = runtime.session_commands().await?;
    let session_id = commands
        .create_session(".".into(), None)
        .await
        .map_err(ClientError::from)?;

    commands
        .submit_input(session_id.clone(), UserInput::text_only(prompt))
        .await
        .map_err(ClientError::from)?;

    let deadline = (timeout_secs > 0)
        .then(|| tokio::time::Instant::now() + tokio::time::Duration::from_secs(timeout_secs));

    loop {
        let recv_result = if let Some(deadline) = deadline {
            tokio::time::timeout_at(deadline, stream.recv())
                .await
                .map_err(|_| ExecError::Timeout(timeout_secs))?
        } else {
            stream.recv().await
        };
        let item = recv_result?;
        let action = render_stream_item(
            &item,
            &session_id,
            jsonl,
            &mut std::io::stdout(),
            &mut std::io::stderr(),
        )?;
        match action {
            NotificationAction::Continue => {},
            NotificationAction::Finish => break,
            NotificationAction::Fail(message) => return Err(ExecError::Failed(message)),
        }
    }
    Ok(())
}

fn render_stream_item(
    item: &RuntimeStreamEvent,
    session_id: &SessionId,
    jsonl: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<NotificationAction, ExecError> {
    match item {
        RuntimeStreamEvent::BootstrapError(message) => {
            if jsonl {
                write_jsonl_error(message, out)?;
                out.flush()?;
            } else {
                writeln!(err, "Error: {message}")?;
                err.flush()?;
            }
            Ok(NotificationAction::Fail(message.clone()))
        },
        RuntimeStreamEvent::Notification(notification) => match notification.as_ref() {
            RuntimeNotification::Event(event) if event.session_id == *session_id => {
                let kind = classify_event(event);
                if jsonl {
                    write_jsonl_event(event, out)?;
                    out.flush()?;
                } else {
                    match kind {
                        NotificationKind::AssistantTextDelta(delta) => {
                            write!(out, "{delta}")?;
                            out.flush()?;
                        },
                        NotificationKind::TurnEnded => {
                            writeln!(out)?;
                            out.flush()?;
                        },
                        NotificationKind::Error(message) => {
                            writeln!(err, "Error: {message}")?;
                            err.flush()?;
                        },
                        NotificationKind::Ignore => {},
                    }
                }
                Ok(match kind {
                    NotificationKind::TurnEnded => NotificationAction::Finish,
                    NotificationKind::Error(message) => {
                        NotificationAction::Fail(message.to_owned())
                    },
                    NotificationKind::AssistantTextDelta(_) | NotificationKind::Ignore => {
                        NotificationAction::Continue
                    },
                })
            },
            _ => Ok(NotificationAction::Continue),
        },
    }
}

fn classify_event(event: &Event) -> NotificationKind<'_> {
    match &event.payload {
        EventPayload::Live(LiveEventPayload::AssistantMessageDelta {
            delta: astrcode_core::event::AssistantDelta::Text(delta),
            ..
        }) => NotificationKind::AssistantTextDelta(delta),
        EventPayload::Durable(DurableEventPayload::TurnEnded { .. }) => NotificationKind::TurnEnded,
        EventPayload::Durable(DurableEventPayload::ErrorOccurred { message, .. })
        | EventPayload::Live(LiveEventPayload::ErrorOccurred { message, .. }) => {
            NotificationKind::Error(message)
        },
        _ => NotificationKind::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use astrcode_core::{
        event::{
            DurableEvent, DurableEventPayload, EventPayload, LiveEvent, LiveEventPayload,
            StoredEvent,
        },
        types::SessionId,
    };

    use super::*;

    fn stream_event(payload: EventPayload) -> RuntimeStreamEvent {
        let event = match payload {
            EventPayload::Durable(payload) => StoredEvent::new(
                1,
                DurableEvent::session(SessionId::from("session-1"), payload),
            )
            .into(),
            EventPayload::Live(payload) => {
                LiveEvent::session(SessionId::from("session-1"), payload).into()
            },
        };
        RuntimeStreamEvent::Notification(Arc::new(RuntimeNotification::Event(Arc::new(event))))
    }

    #[test]
    fn jsonl_output_includes_streaming_delta() {
        let sid = SessionId::from("session-1");
        let item = stream_event(EventPayload::Live(
            LiveEventPayload::AssistantMessageDelta {
                message_id: "message-1".into(),
                delta: astrcode_core::event::AssistantDelta::Text("hello".into()),
            },
        ));
        let mut out = Vec::new();
        let mut err = Vec::new();

        let action = render_stream_item(&item, &sid, true, &mut out, &mut err).unwrap();

        let line: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(line["event"], "event");
        assert_eq!(line["data"]["payload"]["type"], "assistant_message_delta");
        assert_eq!(line["data"]["payload"]["delta"]["delta"], "hello");
        assert!(err.is_empty());
        assert_eq!(action, NotificationAction::Continue);
    }

    #[test]
    fn jsonl_output_includes_turn_completion_before_finishing() {
        let sid = SessionId::from("session-1");
        let item = stream_event(EventPayload::Durable(DurableEventPayload::TurnEnded {
            reason: astrcode_core::event::TurnEndReason::Completed {
                finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
            },
        }));
        let mut out = Vec::new();
        let mut err = Vec::new();

        let action = render_stream_item(&item, &sid, true, &mut out, &mut err).unwrap();

        let line: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(line["data"]["payload"]["type"], "turn_ended");
        assert!(err.is_empty());
        assert_eq!(action, NotificationAction::Finish);
    }

    #[test]
    fn text_output_keeps_plain_transcript_behavior() {
        let sid = SessionId::from("session-1");
        let item = stream_event(EventPayload::Live(
            LiveEventPayload::AssistantMessageDelta {
                message_id: "message-1".into(),
                delta: astrcode_core::event::AssistantDelta::Text("hello".into()),
            },
        ));
        let mut out = Vec::new();
        let mut err = Vec::new();

        let action = render_stream_item(&item, &sid, false, &mut out, &mut err).unwrap();

        assert_eq!(String::from_utf8(out).unwrap(), "hello");
        assert!(err.is_empty());
        assert_eq!(action, NotificationAction::Continue);
    }

    #[test]
    fn bootstrap_and_runtime_errors_return_fail_action() {
        let sid = SessionId::from("session-1");
        let mut out = Vec::new();
        let mut err = Vec::new();

        let bootstrap = RuntimeStreamEvent::BootstrapError("config invalid".into());
        let action = render_stream_item(&bootstrap, &sid, false, &mut out, &mut err).unwrap();
        assert_eq!(action, NotificationAction::Fail("config invalid".into()));
        assert!(String::from_utf8(err).unwrap().contains("config invalid"));

        let mut out = Vec::new();
        let mut err = Vec::new();
        let runtime_err = stream_event(EventPayload::Live(LiveEventPayload::ErrorOccurred {
            code: 500,
            message: "provider down".into(),
            recoverable: false,
        }));
        let action = render_stream_item(&runtime_err, &sid, false, &mut out, &mut err).unwrap();
        assert_eq!(action, NotificationAction::Fail("provider down".into()));
        assert!(String::from_utf8(err).unwrap().contains("provider down"));
    }
}
