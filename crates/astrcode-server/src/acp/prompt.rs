//! ACP v1 prompt execution, event forwarding, input mapping, and tool approval bridge.

use std::{collections::HashSet, sync::Arc};

use agent_client_protocol::{
    Client, Error,
    v1::{
        ConnectionTo, Responder,
        schema::{
            ConfigOptionUpdate, ContentBlock, EmbeddedResourceResource, PermissionOption,
            PermissionOptionId, PermissionOptionKind, PromptRequest, PromptResponse,
            RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
            ResourceLink, SessionNotification, SessionUpdate, StopReason, ToolCallId,
            ToolCallUpdate,
        },
    },
};
use astrcode_core::{
    event::{DurableEventPayload, Event, EventPayload},
    message_attachment::{MessageAttachment, validate_attachments},
    permission::ApprovalDecision,
    time::format_rfc3339,
    types::{SessionId, TurnId, inline_preview},
    user_input::UserInput,
};
use astrcode_runtime::{
    SessionCommandService, session_command_contract::TrackedPromptSubmission,
    turn_scheduler::TurnCompletion,
};
use tokio::sync::broadcast;

use super::{
    events::{self, ClientUpdateCapabilities, CompactionTracker},
    handler_error_to_acp, send_session_notification, session,
};
use crate::bootstrap::ServerApp;

const APPROVAL_OPTION_ALLOW_ONCE: &str = "allow_once";
const APPROVAL_OPTION_ALLOW_ALWAYS: &str = "allow_always";
const APPROVAL_OPTION_REJECT_ONCE: &str = "reject_once";
const APPROVAL_OPTION_REJECT_ALWAYS: &str = "reject_always";
const MAX_SESSION_TITLE_CHARS: usize = 120;

/// Spawn prompt execution off the JSON-RPC dispatch loop so `session/cancel`,
/// `session/request_permission` replies, and concurrent session requests remain
/// responsive while a turn is running.
pub(super) fn spawn_prompt(
    server_app: Arc<ServerApp>,
    client_caps: ClientUpdateCapabilities,
    req: PromptRequest,
    responder: Responder<PromptResponse>,
    cx: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    let prompt_cx = cx.clone();
    cx.spawn(async move {
        let outcome = handle_prompt(req, &server_app, client_caps, &prompt_cx).await;
        let reply_result = match outcome {
            Ok(stop_reason) => responder.respond(PromptResponse::new(stop_reason)),
            Err(error) => responder.respond_with_error(error),
        };
        if let Err(error) = reply_result {
            tracing::debug!(%error, "failed to send ACP prompt response");
        }
        Ok(())
    })
}

async fn handle_prompt(
    req: PromptRequest,
    server_app: &Arc<ServerApp>,
    client_caps: ClientUpdateCapabilities,
    cx: &ConnectionTo<Client>,
) -> Result<StopReason, Error> {
    let session_id = SessionId::from(req.session_id.to_string());
    let input = prompt_to_user_input(&req.prompt)?;
    let event_bus = Arc::clone(server_app.event_bus());
    let session_commands = server_app.session_commands().clone();
    let has_session_title = server_app
        .runtime()
        .session_manager()
        .read_model(&session_id)
        .await
        .ok()
        .is_some_and(|model| model.first_user_message().is_some());
    let mut event_rx = event_bus.subscribe_conversation_events(&session_id);

    let (turn_id, mut completion_rx) = match session_commands
        .submit_input_with_completion(session_id.clone(), input)
        .await
        .map_err(handler_error_to_acp)?
    {
        TrackedPromptSubmission::Handled { message, is_error } => {
            let mut forwarder = PromptForwarder::new(
                &session_id,
                server_app,
                &session_commands,
                client_caps,
                "command",
                has_session_title,
                cx,
            );
            forwarder.drain_command_events(&mut event_rx);
            if !message.is_empty() {
                let text = if is_error {
                    format!("[Error] {message}")
                } else {
                    message
                };
                send_session_notification(
                    cx,
                    SessionNotification::new(session_id.to_string(), events::text_chunk(text)),
                );
            }
            return Ok(StopReason::EndTurn);
        },
        TrackedPromptSubmission::Started {
            turn_id,
            completion,
        } => (turn_id, completion),
    };

    let mut accepted_sessions = HashSet::new();
    accepted_sessions.insert(session_id.clone());
    let mut forwarder = PromptForwarder::new(
        &session_id,
        server_app,
        &session_commands,
        client_caps,
        turn_id.as_str(),
        has_session_title,
        cx,
    );

    let completion = wait_for_turn_completion(&mut event_rx, &mut completion_rx, |event| {
        if event_belongs_to_prompt(&event, &accepted_sessions, &turn_id) {
            forwarder.forward_event(&event);
        }
    })
    .await;
    forwarder.flush_turn_events(&mut event_rx, &accepted_sessions, &turn_id);

    match completion {
        Ok(TurnCompletion::Completed { finish_reason }) => {
            Ok(stop_reason_from_finish_reason(&finish_reason))
        },
        Ok(TurnCompletion::Failed { error }) => {
            tracing::warn!(error, "ACP prompt turn failed");
            Ok(StopReason::Cancelled)
        },
        Ok(TurnCompletion::Dropped) => Ok(StopReason::Cancelled),
        // `TurnScheduler::abort` settles the active turn out-of-band, so the
        // detached completion watcher exits on `FinishOutcome::Stale` and drops
        // `completion_tx` without sending.
        Err(_) => Ok(StopReason::Cancelled),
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

struct PromptForwarder<'a> {
    acp_session_id: &'a SessionId,
    server_app: &'a Arc<ServerApp>,
    session_commands: &'a SessionCommandService,
    client_caps: ClientUpdateCapabilities,
    compaction_tracker: CompactionTracker,
    has_session_title: bool,
    cx: &'a ConnectionTo<Client>,
}

impl<'a> PromptForwarder<'a> {
    fn new(
        acp_session_id: &'a SessionId,
        server_app: &'a Arc<ServerApp>,
        session_commands: &'a SessionCommandService,
        client_caps: ClientUpdateCapabilities,
        compaction_prefix: &str,
        has_session_title: bool,
        cx: &'a ConnectionTo<Client>,
    ) -> Self {
        Self {
            acp_session_id,
            server_app,
            session_commands,
            client_caps,
            compaction_tracker: CompactionTracker::new(compaction_prefix),
            has_session_title,
            cx,
        }
    }

    fn drain_command_events(&mut self, event_rx: &mut broadcast::Receiver<Arc<Event>>) {
        while let Ok(event) = event_rx.try_recv() {
            if event.session_id == *self.acp_session_id && event.turn_id.is_none() {
                self.forward_event(&event);
            }
        }
    }

    /// Deterministic flush of queued events after completion signal.
    fn flush_turn_events(
        &mut self,
        event_rx: &mut broadcast::Receiver<Arc<Event>>,
        accepted_sessions: &HashSet<SessionId>,
        turn_id: &TurnId,
    ) {
        while let Ok(event) = event_rx.try_recv() {
            if event_belongs_to_prompt(&event, accepted_sessions, turn_id) {
                self.forward_event(&event);
            }
        }
    }

    fn forward_event(&mut self, event: &Event) {
        for acp_notif in events::to_session_notifications(
            self.acp_session_id.as_str(),
            &event.payload,
            self.client_caps,
            &mut self.compaction_tracker,
        ) {
            send_session_notification(self.cx, acp_notif);
        }

        match &event.payload {
            EventPayload::Durable(DurableEventPayload::ToolApprovalRequested {
                call_id,
                tool_name,
                prompt,
                arguments,
                ..
            }) => {
                forward_tool_approval_request(
                    self.acp_session_id,
                    call_id.as_str(),
                    tool_name,
                    prompt,
                    arguments,
                    self.session_commands,
                    self.cx,
                );
            },
            EventPayload::Durable(DurableEventPayload::SessionModelConfigured { selection }) => {
                let options = session::build_session_config_options_from_override(
                    self.server_app,
                    selection.as_ref(),
                );
                if !options.is_empty() {
                    send_session_notification(
                        self.cx,
                        SessionNotification::new(
                            self.acp_session_id.to_string(),
                            SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(options)),
                        ),
                    );
                }
            },
            EventPayload::Durable(DurableEventPayload::UserMessage { text, .. }) => {
                let title = if !self.has_session_title && !text.trim().is_empty() {
                    self.has_session_title = true;
                    Some(inline_preview(text.trim(), MAX_SESSION_TITLE_CHARS))
                } else {
                    None
                };
                let updated_at = Some(format_rfc3339(event.timestamp));
                if let Some(notif) = events::session_info_notification(
                    self.acp_session_id.as_str(),
                    title,
                    updated_at,
                ) {
                    send_session_notification(self.cx, notif);
                }
            },
            _ => {},
        }
    }
}

fn forward_tool_approval_request(
    session_id: &SessionId,
    call_id: &str,
    tool_name: &str,
    prompt: &str,
    arguments: &serde_json::Value,
    session_commands: &SessionCommandService,
    cx: &ConnectionTo<Client>,
) {
    let title = if prompt.trim().is_empty() {
        events::format_tool_title(tool_name, arguments)
    } else {
        format!("{tool_name}: {}", prompt.trim())
    };
    let fields = events::pending_tool_call_fields(tool_name, title, arguments);
    let tool_call = ToolCallUpdate::new(ToolCallId::new(call_id), fields);
    let options = vec![
        PermissionOption::new(
            PermissionOptionId::new(APPROVAL_OPTION_ALLOW_ONCE),
            "Allow once",
            PermissionOptionKind::AllowOnce,
        ),
        PermissionOption::new(
            PermissionOptionId::new(APPROVAL_OPTION_ALLOW_ALWAYS),
            "Allow always",
            PermissionOptionKind::AllowAlways,
        ),
        PermissionOption::new(
            PermissionOptionId::new(APPROVAL_OPTION_REJECT_ONCE),
            "Deny once",
            PermissionOptionKind::RejectOnce,
        ),
        PermissionOption::new(
            PermissionOptionId::new(APPROVAL_OPTION_REJECT_ALWAYS),
            "Deny always",
            PermissionOptionKind::RejectAlways,
        ),
    ];

    let request = RequestPermissionRequest::new(session_id.to_string(), tool_call, options);
    let session_commands = session_commands.clone();
    let session_id = session_id.clone();
    let call_id = call_id.to_owned();
    let _ = cx.send_request(request).on_receiving_result(move |result| {
        async move {
            match result {
                Ok(response) => {
                    let decision = permission_response_to_decision(&response);
                    if let Err(error) = session_commands
                        .resolve_tool_approval(&session_id, &call_id, decision)
                        .await
                    {
                        tracing::debug!(
                            %session_id,
                            %call_id,
                            %error,
                            "failed to resolve tool approval from ACP client"
                        );
                    }
                },
                Err(error) => {
                    // Client may not implement `session/request_permission`, or approval
                    // may be resolved by another attached UI (e.g. Desktop). Keep the
                    // ACP connection alive.
                    tracing::debug!(
                        %session_id,
                        %call_id,
                        %error,
                        "ACP client did not complete tool permission request"
                    );
                },
            }
            Ok(())
        }
    });
}

fn permission_response_to_decision(response: &RequestPermissionResponse) -> ApprovalDecision {
    match &response.outcome {
        RequestPermissionOutcome::Selected(selected) => match selected.option_id.0.as_ref() {
            APPROVAL_OPTION_ALLOW_ONCE => ApprovalDecision::AllowOnce,
            APPROVAL_OPTION_ALLOW_ALWAYS => ApprovalDecision::AllowAlways,
            APPROVAL_OPTION_REJECT_ALWAYS => ApprovalDecision::DenyAlways,
            _ => ApprovalDecision::DenyOnce,
        },
        RequestPermissionOutcome::Cancelled | _ => ApprovalDecision::DenyOnce,
    }
}

fn event_belongs_to_prompt(
    event: &Event,
    accepted_sessions: &HashSet<SessionId>,
    turn_id: &TurnId,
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

fn prompt_to_user_input(blocks: &[ContentBlock]) -> Result<UserInput, Error> {
    let mut parts = Vec::new();
    let mut attachments = Vec::new();

    for (index, block) in blocks.iter().enumerate() {
        match block {
            ContentBlock::Text(tc) => {
                if !tc.text.is_empty() {
                    parts.push(tc.text.clone());
                }
            },
            ContentBlock::ResourceLink(link) => {
                parts.push(resource_link_text(link));
            },
            ContentBlock::Image(image) => {
                let filename = image
                    .uri
                    .as_deref()
                    .and_then(filename_from_uri)
                    .unwrap_or_else(|| {
                        let ext = image_extension_from_mime(&image.mime_type);
                        format!("image-{}.{ext}", index + 1)
                    });
                attachments.push(MessageAttachment::inline(
                    filename,
                    image.data.clone(),
                    image.mime_type.clone(),
                ));
            },
            ContentBlock::Resource(embedded) => match &embedded.resource {
                EmbeddedResourceResource::TextResourceContents(text) => {
                    let filename = filename_from_uri(&text.uri)
                        .unwrap_or_else(|| format!("resource-{}.txt", index + 1));
                    let media_type = text
                        .mime_type
                        .clone()
                        .unwrap_or_else(|| "text/plain".to_string());
                    attachments.push(MessageAttachment::inline(
                        filename,
                        text.text.clone(),
                        media_type,
                    ));
                },
                EmbeddedResourceResource::BlobResourceContents(blob) => {
                    let filename = filename_from_uri(&blob.uri)
                        .unwrap_or_else(|| format!("resource-{}.bin", index + 1));
                    let media_type = blob
                        .mime_type
                        .clone()
                        .unwrap_or_else(|| "application/octet-stream".to_string());
                    attachments.push(MessageAttachment::inline(
                        filename,
                        blob.blob.clone(),
                        media_type,
                    ));
                },
                _ => return Err(unsupported_prompt_block("embedded resource")),
            },
            ContentBlock::Audio(_) => return Err(unsupported_prompt_block("audio")),
            _ => return Err(unsupported_prompt_block("unknown")),
        }
    }

    validate_attachments(&attachments)
        .map_err(|error| Error::invalid_params().data(error.to_string()))?;

    let input = UserInput {
        text: parts.join("\n\n"),
        attachments,
    };
    if !input.can_submit() {
        return Err(Error::invalid_params().data("prompt must contain text, images, or resources"));
    }

    Ok(input)
}

fn filename_from_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let candidate = without_query.rsplit(['/', '\\']).next()?.trim();
    (!candidate.is_empty()).then(|| candidate.to_owned())
}

fn image_extension_from_mime(mime: &str) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    }
}

fn resource_link_text(link: &ResourceLink) -> String {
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agent_client_protocol::v1::schema::{
        AudioContent, ContentBlock, EmbeddedResource, EmbeddedResourceResource, ImageContent,
        ResourceLink, SelectedPermissionOutcome, TextContent, TextResourceContents,
    };
    use astrcode_core::{
        blob::InlineOrBlob,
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
    fn prompt_to_user_input_maps_text_resource_links_images_and_embedded_resources() {
        let blocks = vec![
            ContentBlock::Text(TextContent::new("look at this")),
            ContentBlock::ResourceLink(
                ResourceLink::new("notes.md", "file:///workspace/notes.md")
                    .title(Some("Notes".to_string()))
                    .description(Some("project notes".to_string())),
            ),
            ContentBlock::Image(
                ImageContent::new("AQID", "image/png").uri(Some("file:///tmp/shot.png".into())),
            ),
            ContentBlock::Resource(EmbeddedResource::new(
                EmbeddedResourceResource::TextResourceContents(
                    TextResourceContents::new("fn main() {}", "file:///workspace/src/main.rs")
                        .mime_type(Some("text/x-rust".into())),
                ),
            )),
        ];

        let input = prompt_to_user_input(&blocks).unwrap();

        assert!(input.text.contains("look at this"));
        assert!(input.text.contains("[Resource: Notes]"));
        assert!(input.text.contains("file:///workspace/notes.md"));
        assert!(input.text.contains("project notes"));
        assert_eq!(input.attachments.len(), 2);
        assert_eq!(input.attachments[0].filename, "shot.png");
        assert_eq!(input.attachments[0].media_type, "image/png");
        assert_eq!(
            input.attachments[0].data,
            InlineOrBlob::Inline("AQID".into())
        );
        assert_eq!(input.attachments[1].filename, "main.rs");
        assert_eq!(input.attachments[1].media_type, "text/x-rust");
        assert_eq!(
            input.attachments[1].data,
            InlineOrBlob::Inline("fn main() {}".into())
        );
    }

    #[test]
    fn prompt_to_user_input_rejects_audio_and_invalid_image_base64() {
        let audio_err =
            prompt_to_user_input(&[ContentBlock::Audio(AudioContent::new("AA==", "audio/wav"))])
                .unwrap_err();
        assert_eq!(audio_err.code, Error::invalid_params().code);

        let bad_img_err = prompt_to_user_input(&[ContentBlock::Image(ImageContent::new(
            "not-valid-base64!!!",
            "image/png",
        ))])
        .unwrap_err();
        assert_eq!(bad_img_err.code, Error::invalid_params().code);
    }

    #[test]
    fn permission_response_maps_selected_options_and_cancellation() {
        assert_eq!(
            permission_response_to_decision(&RequestPermissionResponse::new(
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    APPROVAL_OPTION_ALLOW_ONCE
                )),
            )),
            ApprovalDecision::AllowOnce
        );
        assert_eq!(
            permission_response_to_decision(&RequestPermissionResponse::new(
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    APPROVAL_OPTION_ALLOW_ALWAYS
                )),
            )),
            ApprovalDecision::AllowAlways
        );
        assert_eq!(
            permission_response_to_decision(&RequestPermissionResponse::new(
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    APPROVAL_OPTION_REJECT_ONCE
                )),
            )),
            ApprovalDecision::DenyOnce
        );
        assert_eq!(
            permission_response_to_decision(&RequestPermissionResponse::new(
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    APPROVAL_OPTION_REJECT_ALWAYS
                )),
            )),
            ApprovalDecision::DenyAlways
        );
        assert_eq!(
            permission_response_to_decision(&RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled,
            )),
            ApprovalDecision::DenyOnce
        );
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
