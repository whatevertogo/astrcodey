use astrcode_core::{
    event::{
        DurableEvent, DurableEventPayload, PersistedSystemPrompt, RenderedSystemPrompt,
        SessionStarted, SystemPromptSource,
    },
    tool::SessionToolSelection,
    types::{SessionId, new_message_id},
};

pub(crate) fn started_event(session_id: &SessionId) -> DurableEvent {
    DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::SessionStarted(SessionStarted {
            working_dir: "/workspace".into(),
            model_id: "model-a".into(),
            model_override: None,
            parent: None,
            tool_selection: SessionToolSelection::default(),
            source_extension: None,
            initial_system_prompt: PersistedSystemPrompt {
                prompt: RenderedSystemPrompt::dynamic_only("system"),
                extra_system_prompt: None,
                source: SystemPromptSource::Native,
            },
        }),
    )
}

pub(crate) fn user_event(session_id: &SessionId, text: &str) -> DurableEvent {
    DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::UserMessage {
            message_id: new_message_id(),
            text: text.into(),
            attachments: vec![],
            accepted_seq: None,
        },
    )
}
