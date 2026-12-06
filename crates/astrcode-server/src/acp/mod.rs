//! ACP (Agent Client Protocol) server adapter.
//!
//! Bridges the ACP JSON-RPC protocol (over stdio or HTTP WebSocket) to astrcode's
//! session command service and event bus. This module is purely a DTO-mapping
//! boundary — no session-runtime types leak through.

mod events;

use std::{collections::HashSet, sync::Arc};

use agent_client_protocol::{
    Agent, ByteStreams, Client, ConnectTo, Error,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo, Dispatch, Responder,
        schema::{
            AgentCapabilities, AgentNotification, CancelNotification, InitializeRequest,
            InitializeResponse, NewSessionRequest, NewSessionResponse, PromptRequest,
            PromptResponse, SessionId as AcpSessionId, StopReason,
        },
    },
};
use astrcode_core::{event::Event, types::SessionId};
use astrcode_runtime::{
    HandlerError, RuntimeEventBus, SessionCommandService, turn_scheduler::TurnCompletion,
};
use tokio::sync::broadcast;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::bootstrap::ServerApp;

/// Serve a single ACP connection over any transport (stdio, WebSocket, or in-memory channel)
/// against an already-owned [`ServerApp`].
///
/// Unlike [`run_acp_server`], closing this connection does not shut down `server_app`,
/// allowing shared servers (such as HTTP/desktop sidecar) to accept multiple ACP clients
/// concurrently. If `server_app`'s shutdown token is cancelled, the connection exits cleanly.
pub async fn serve_acp_connection<T>(
    server_app: Arc<ServerApp>,
    transport: T,
) -> agent_client_protocol::Result<()>
where
    T: ConnectTo<Agent>,
{
    server_app.initialize().await;
    let event_bus = Arc::clone(server_app.event_bus());
    let session_commands = server_app.session_commands().clone();
    let shutdown_token = server_app.runtime().shutdown_token().clone();

    let connection = Agent
        .v1()
        .name("astrcode")
        .on_receive_request(
            {
                async move |req: InitializeRequest,
                            responder: Responder<InitializeResponse>,
                            _cx: ConnectionTo<Client>| {
                    let _ = req; // accept whatever version the client sends
                    responder.respond(
                        InitializeResponse::new(ProtocolVersion::V1)
                            .agent_capabilities(AgentCapabilities::new())
                            .agent_info(agent_client_protocol::v1::schema::Implementation::new(
                                "astrcode",
                                env!("CARGO_PKG_VERSION"),
                            )),
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let session_commands = session_commands.clone();

                async move |req: NewSessionRequest,
                            responder: Responder<NewSessionResponse>,
                            _cx: ConnectionTo<Client>| {
                    let working_dir = req.cwd.to_string_lossy().to_string();
                    match session_commands.create_session(working_dir, None).await {
                        Ok(session_id) => {
                            let acp_sid = AcpSessionId::new(session_id.to_string());
                            responder.respond(NewSessionResponse::new(acp_sid))
                        },
                        Err(e) => responder.respond_with_internal_error(e.to_string()),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let session_commands = session_commands.clone();
                let event_bus = Arc::clone(&event_bus);

                async move |req: PromptRequest,
                            responder: Responder<PromptResponse>,
                            cx: ConnectionTo<Client>| {
                    match handle_prompt(req, &session_commands, &event_bus, &cx).await {
                        Ok(stop_reason) => responder.respond(PromptResponse::new(stop_reason)),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let session_commands = session_commands.clone();

                async move |notif: CancelNotification, _cx: ConnectionTo<Client>| {
                    let sid = SessionId::from(notif.session_id.to_string());
                    let _ = session_commands.abort_session(&sid).await;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_dispatch(
            async move |message: Dispatch, _cx: ConnectionTo<Client>| match message {
                Dispatch::Request(_, responder) => {
                    responder.respond_with_error(Error::method_not_found())
                },
                Dispatch::Notification(_) | Dispatch::Response(_, _) => Ok(()),
            },
            agent_client_protocol::on_receive_dispatch!(),
        )
        .connect_to(transport);

    tokio::select! {
        biased;
        () = shutdown_token.cancelled() => Ok(()),
        result = connection => result,
    }
}

/// Run the standalone ACP server, reading from stdin and writing to stdout.
///
/// This function blocks until the connection is closed or an unrecoverable
/// error occurs, then shuts down `server_app`.
pub async fn run_acp_server(server_app: Arc<ServerApp>) -> agent_client_protocol::Result<()> {
    let result = serve_acp_connection(
        Arc::clone(&server_app),
        ByteStreams::new(
            tokio::io::stdout().compat_write(),
            tokio::io::stdin().compat(),
        ),
    )
    .await;
    server_app.shutdown().await;
    result
}

async fn handle_prompt(
    req: PromptRequest,
    session_commands: &SessionCommandService,
    event_bus: &Arc<RuntimeEventBus>,
    cx: &ConnectionTo<Client>,
) -> Result<StopReason, Error> {
    let session_id = SessionId::from(req.session_id.to_string());
    let text = prompt_to_text(&req.prompt)?;
    let mut event_rx = event_bus.subscribe_conversation_events(&session_id);

    let (turn_id, mut completion_rx) = session_commands
        .submit_input_with_completion(
            session_id.clone(),
            astrcode_core::user_input::UserInput::text_only(text),
        )
        .await
        .map_err(handler_error_to_acp)?;

    let mut accepted_sessions = HashSet::new();
    accepted_sessions.insert(session_id.clone());
    let acp_session_id = session_id;

    let completion = wait_for_turn_completion(&mut event_rx, &mut completion_rx, |event| {
        if event_belongs_to_prompt(&event, &accepted_sessions, &turn_id) {
            forward_event(&event, &acp_session_id, cx);
        }
    })
    .await;
    flush_queued_events(
        &mut event_rx,
        &accepted_sessions,
        &turn_id,
        &acp_session_id,
        cx,
    );
    match completion {
        Ok(TurnCompletion::Completed { finish_reason }) => {
            Ok(stop_reason_from_finish_reason(&finish_reason))
        },
        Ok(TurnCompletion::Failed { error }) => {
            tracing::warn!(error, "ACP prompt turn failed");
            Ok(StopReason::Cancelled)
        },
        Ok(TurnCompletion::Dropped) => Ok(StopReason::Cancelled),
        Err(_) => Ok(StopReason::EndTurn),
    }
}

async fn wait_for_turn_completion(
    event_rx: &mut broadcast::Receiver<Arc<Event>>,
    completion_rx: &mut tokio::sync::oneshot::Receiver<TurnCompletion>,
    mut forward: impl FnMut(Arc<Event>),
) -> Result<TurnCompletion, tokio::sync::oneshot::error::RecvError> {
    let mut receive_events = true;
    loop {
        tokio::select! {
            result = event_rx.recv(), if receive_events => {
                match result {
                    Ok(event) => forward(event),
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "ACP event receiver lagged; waiting for turn completion"
                        );
                    },
                    Err(broadcast::error::RecvError::Closed) => {
                        receive_events = false;
                    },
                }
            },
            completion = &mut *completion_rx => return completion,
        }
    }
}

/// Deterministic flush of queued events after completion signal.
/// Uses `try_recv` to drain without blocking.
fn flush_queued_events(
    event_rx: &mut broadcast::Receiver<Arc<Event>>,
    accepted_sessions: &HashSet<SessionId>,
    turn_id: &astrcode_core::types::TurnId,
    acp_session_id: &SessionId,
    cx: &ConnectionTo<Client>,
) {
    while let Ok(event) = event_rx.try_recv() {
        if event_belongs_to_prompt(&event, accepted_sessions, turn_id) {
            forward_event(&event, acp_session_id, cx);
        }
    }
}

fn forward_event(event: &Event, acp_session_id: &SessionId, cx: &ConnectionTo<Client>) {
    if let Some(acp_notif) =
        events::to_session_notification(acp_session_id.as_str(), &event.payload)
    {
        let agent_notif = AgentNotification::SessionNotification(acp_notif);
        let _ = cx.send_notification(agent_notif);
    }
}

fn event_belongs_to_prompt(
    event: &Event,
    accepted_sessions: &HashSet<SessionId>,
    turn_id: &astrcode_core::types::TurnId,
) -> bool {
    if !accepted_sessions.contains(&event.session_id) {
        return false;
    }

    event
        .turn_id
        .as_ref()
        .is_none_or(|event_turn_id| event_turn_id == turn_id)
}

fn stop_reason_from_finish_reason(finish_reason: &str) -> StopReason {
    match finish_reason {
        "aborted" | "cancelled" | "interrupted" => StopReason::Cancelled,
        "length" | "max_tokens" => StopReason::MaxTokens,
        "refusal" => StopReason::Refusal,
        _ => StopReason::EndTurn,
    }
}

fn prompt_to_text(
    blocks: &[agent_client_protocol::v1::schema::ContentBlock],
) -> Result<String, Error> {
    let mut parts = Vec::new();

    for block in blocks {
        match block {
            agent_client_protocol::v1::schema::ContentBlock::Text(tc) => {
                if !tc.text.is_empty() {
                    parts.push(tc.text.clone());
                }
            },
            agent_client_protocol::v1::schema::ContentBlock::ResourceLink(link) => {
                parts.push(resource_link_text(link));
            },
            agent_client_protocol::v1::schema::ContentBlock::Image(_) => {
                return Err(unsupported_prompt_block("image"));
            },
            agent_client_protocol::v1::schema::ContentBlock::Audio(_) => {
                return Err(unsupported_prompt_block("audio"));
            },
            agent_client_protocol::v1::schema::ContentBlock::Resource(_) => {
                return Err(unsupported_prompt_block("embedded resource"));
            },
            _ => return Err(unsupported_prompt_block("unknown")),
        }
    }

    if parts.is_empty() {
        return Err(Error::invalid_params().data("prompt must contain text or resource links"));
    }

    Ok(parts.join("\n\n"))
}

fn resource_link_text(link: &agent_client_protocol::v1::schema::ResourceLink) -> String {
    let label = link.title.as_deref().unwrap_or(&link.name);
    let mut text = format!("[Resource: {label}]\nURI: {}", link.uri);

    if let Some(description) = &link.description {
        text.push_str("\nDescription: ");
        text.push_str(description);
    }

    if let Some(mime_type) = &link.mime_type {
        text.push_str("\nMIME: ");
        text.push_str(mime_type);
    }

    text
}

fn unsupported_prompt_block(kind: &str) -> Error {
    Error::invalid_params().data(format!("ACP prompt {kind} blocks are not supported"))
}

fn handler_error_to_acp(error: HandlerError) -> Error {
    match error {
        HandlerError::TurnAlreadyRunning | HandlerError::CompactBlocked => {
            Error::new(40900, error.to_string())
        },
        HandlerError::NoActiveSession => Error::new(40400, error.to_string()),
        HandlerError::SessionNotFound(_) => Error::new(40401, error.to_string()),
        HandlerError::UnknownCommand(_) => Error::invalid_params().data(error.to_string()),
        HandlerError::NoActiveTurn
        | HandlerError::SessionManager(_)
        | HandlerError::Session(_)
        | HandlerError::Turn(_)
        | HandlerError::Llm(_)
        | HandlerError::Extension(_)
        | HandlerError::ConfigPublication(_)
        | HandlerError::InvalidRequest(_)
        | HandlerError::ApprovalUnavailable(_)
        | HandlerError::SessionClose(_) => Error::internal_error().data(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agent_client_protocol::v1::schema::{ContentBlock, ResourceLink, TextContent};
    use astrcode_core::{
        event::{
            DurableEvent, DurableEventPayload, Event, LiveEvent, LiveEventPayload, StoredEvent,
        },
        types::{SessionId, TurnId},
    };

    use super::*;

    fn durable_event(
        session_id: SessionId,
        turn_id: Option<TurnId>,
        payload: DurableEventPayload,
    ) -> Event {
        StoredEvent::new(1, DurableEvent::new(session_id, turn_id, payload)).into()
    }

    fn live_event(
        session_id: SessionId,
        turn_id: Option<TurnId>,
        payload: LiveEventPayload,
    ) -> Event {
        LiveEvent::new(session_id, turn_id, payload).into()
    }

    #[test]
    fn prompt_to_text_keeps_text_and_resource_links() {
        let blocks = vec![
            ContentBlock::Text(TextContent::new("look at this")),
            ContentBlock::ResourceLink(
                ResourceLink::new("notes.md", "file:///workspace/notes.md")
                    .title(Some("Notes".to_string()))
                    .description(Some("project notes".to_string())),
            ),
        ];

        let text = prompt_to_text(&blocks).unwrap();

        assert!(text.contains("look at this"));
        assert!(text.contains("[Resource: Notes]"));
        assert!(text.contains("file:///workspace/notes.md"));
        assert!(text.contains("project notes"));
    }

    #[test]
    fn prompt_to_text_rejects_unsupported_blocks() {
        let err = prompt_to_text(&[ContentBlock::Resource(
            agent_client_protocol::v1::schema::EmbeddedResource::new(
                agent_client_protocol::v1::schema::EmbeddedResourceResource::TextResourceContents(
                    agent_client_protocol::v1::schema::TextResourceContents::new(
                        "contents",
                        "file:///workspace/notes.md",
                    ),
                ),
            ),
        )])
        .unwrap_err();

        assert_eq!(err.code, Error::invalid_params().code);
    }

    #[test]
    fn event_filter_rejects_other_turn_completion_events() {
        let session_id = SessionId::from("session-1");
        let turn_id = TurnId::from("turn-1");
        let other_turn = TurnId::from("turn-2");
        let event = durable_event(
            session_id.clone(),
            Some(other_turn),
            DurableEventPayload::TurnEnded {
                reason: astrcode_core::event::TurnEndReason::Completed {
                    finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                },
            },
        );

        let mut accepted = HashSet::new();
        accepted.insert(session_id);
        assert!(!event_belongs_to_prompt(&event, &accepted, &turn_id));
    }

    #[test]
    fn event_filter_accepts_an_explicitly_registered_child_session() {
        let parent_session = SessionId::from("parent-1");
        let child_session = SessionId::from("child-1");
        let turn_id = TurnId::from("turn-1");

        let mut accepted = HashSet::new();
        accepted.insert(parent_session.clone());

        let parent_event = live_event(
            parent_session,
            Some(turn_id.clone()),
            LiveEventPayload::AssistantMessageDelta {
                message_id: "msg-1".into(),
                delta: astrcode_core::event::AssistantDelta::Text("hello".into()),
            },
        );
        assert!(event_belongs_to_prompt(&parent_event, &accepted, &turn_id));

        let child_event = live_event(
            child_session.clone(),
            Some(turn_id.clone()),
            LiveEventPayload::AssistantMessageDelta {
                message_id: "msg-2".into(),
                delta: astrcode_core::event::AssistantDelta::Text("world".into()),
            },
        );
        assert!(!event_belongs_to_prompt(&child_event, &accepted, &turn_id));

        accepted.insert(child_session);
        assert!(event_belongs_to_prompt(&child_event, &accepted, &turn_id));
    }

    #[test]
    fn event_filter_rejects_unrelated_session_with_none_turn_id() {
        let session_id = SessionId::from("session-1");
        let unrelated_session = SessionId::from("session-2");
        let turn_id = TurnId::from("turn-1");

        let mut accepted = HashSet::new();
        accepted.insert(session_id);

        // Event from unrelated session with None turn_id should be rejected
        let event = durable_event(unrelated_session, None, DurableEventPayload::TurnStarted);
        assert!(!event_belongs_to_prompt(&event, &accepted, &turn_id));
    }

    #[tokio::test]
    async fn event_stream_failures_do_not_complete_the_prompt() {
        let session_id = SessionId::from("session-1");
        let turn_id = TurnId::from("turn-1");
        let (events_tx, mut event_rx) = broadcast::channel(1);
        events_tx
            .send(Arc::new(live_event(
                session_id.clone(),
                Some(turn_id.clone()),
                LiveEventPayload::AgentRunStarted,
            )))
            .unwrap();
        events_tx
            .send(Arc::new(live_event(
                session_id,
                Some(turn_id),
                LiveEventPayload::AgentRunEnded {
                    reason: astrcode_core::event::TurnEndReason::Completed {
                        finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                    },
                },
            )))
            .unwrap();
        let event_forwarded = Arc::new(tokio::sync::Notify::new());
        let completion_after_event = Arc::clone(&event_forwarded);
        let (completion_tx, mut completion_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            completion_after_event.notified().await;
            let _ = completion_tx.send(TurnCompletion::Completed {
                finish_reason: "stop".into(),
            });
        });

        let forwarded = Arc::new(AtomicUsize::new(0));
        let forwarded_by_callback = Arc::clone(&forwarded);
        let event_forwarded_by_callback = Arc::clone(&event_forwarded);
        let completion = wait_for_turn_completion(&mut event_rx, &mut completion_rx, move |_| {
            forwarded_by_callback.fetch_add(1, Ordering::Relaxed);
            event_forwarded_by_callback.notify_one();
        })
        .await
        .unwrap();
        assert!(matches!(completion, TurnCompletion::Completed { .. }));
        assert_eq!(
            forwarded.load(Ordering::Relaxed),
            1,
            "latest event should be consumed after lag"
        );

        let (closed_tx, mut closed_rx) = broadcast::channel(1);
        drop(closed_tx);
        let (completion_tx, mut completion_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            let _ = completion_tx.send(TurnCompletion::Dropped);
        });

        let completion = wait_for_turn_completion(&mut closed_rx, &mut completion_rx, |_| {})
            .await
            .unwrap();
        assert!(matches!(completion, TurnCompletion::Dropped));
    }
}
