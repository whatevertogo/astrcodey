use super::*;
use crate::{
    tool::SessionToolSelection,
    types::{SessionId, TurnId, new_message_id},
};

fn initial_prompt() -> PersistedSystemPrompt {
    PersistedSystemPrompt {
        text: "system".into(),
        fingerprint: "fingerprint".into(),
        extra_system_prompt: None,
        source: SystemPromptSource::Native,
    }
}

#[test]
fn versioned_fork_usage_anchor_is_kept_out_of_the_wire_payload() {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
    enum LegacyPayload {
        SessionForked {
            source_session_id: SessionId,
            source_cursor: String,
            first_user_message: Option<String>,
            messages: Vec<crate::llm::TranscriptMessage>,
        },
    }
    #[derive(serde::Deserialize)]
    struct LegacyStoredEvent {
        seq: u64,
        #[serde(flatten)]
        event: EventEnvelope<LegacyPayload>,
    }

    let messages = vec![crate::llm::TranscriptMessage::plain(
        crate::llm::LlmMessage::user("inherited"),
    )];
    let stored = StoredEvent::new(
        1,
        DurableEvent::session(
            SessionId::from("fork"),
            DurableEventPayload::SessionForked {
                source_session_id: SessionId::from("source"),
                source_cursor: "10".into(),
                first_user_message: Some("inherited".into()),
                messages: messages.clone(),
                input_token_anchor: Some(ContextTokenAnchor {
                    context_tokens: 180_000,
                    model_context_window: 200_000,
                    covered_message_count: 1,
                }),
            },
        ),
    );
    let json = serde_json::to_value(&stored).unwrap();
    assert_eq!(json["format_version"], EVENT_FORMAT_VERSION);
    let legacy: LegacyStoredEvent = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(legacy.seq, 1);
    let LegacyPayload::SessionForked {
        source_session_id,
        source_cursor,
        first_user_message,
        messages: inherited,
    } = legacy.event.payload;
    assert_eq!(source_session_id.as_str(), "source");
    assert_eq!(source_cursor, "10");
    assert_eq!(first_user_message.as_deref(), Some("inherited"));
    assert_eq!(inherited, messages);
    assert_eq!(serde_json::from_value::<StoredEvent>(json).unwrap(), stored);

    let mut misplaced = serde_json::to_value(StoredEvent::new(
        2,
        DurableEvent::session(SessionId::from("fork"), DurableEventPayload::TurnStarted),
    ))
    .unwrap();
    misplaced["input_token_anchor"] = serde_json::json!({
        "context_tokens": 1, "model_context_window": 200_000, "covered_message_count": 0,
    });
    assert!(serde_json::from_value::<StoredEvent>(misplaced).is_err());
}

#[test]
fn event_lifecycles_have_distinct_envelopes_and_wire_shapes() {
    let session_id = SessionId::from("session-1");
    let durable = DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::SessionStarted(SessionStarted {
            working_dir: ".".into(),
            model_id: "model".into(),
            model_override: None,
            parent: None,
            tool_selection: SessionToolSelection::default(),
            source_extension: None,
            initial_system_prompt: initial_prompt(),
        }),
    );
    let stored = StoredEvent::new(0, durable);
    let live = LiveEvent::session(
        session_id,
        LiveEventPayload::CompactionEnded {
            outcome: crate::event::CompactionOutcome::Completed {
                messages_removed: 3,
            },
        },
    );

    let stored_json = serde_json::to_value(Event::from(&stored)).unwrap();
    let live_json = serde_json::to_value(Event::from(live)).unwrap();

    assert_eq!(stored_json["seq"], 0);
    assert_eq!(stored_json["payload"]["type"], "session_started");
    assert_eq!(
        stored_json["payload"]["initial_system_prompt"]["text"],
        "system"
    );
    assert!(live_json.get("seq").is_none());
    assert_eq!(live_json["payload"]["type"], "compaction_ended");
    assert_eq!(live_json["payload"]["outcome"]["messages_removed"], 3);

    let decoded: StoredEvent =
        serde_json::from_value(serde_json::to_value(&stored).unwrap()).unwrap();
    assert_eq!(decoded, stored);
    let record = serde_json::to_value(&stored).unwrap();
    assert_eq!(record["format_version"], EVENT_FORMAT_VERSION);
    for version in [
        None,
        Some(serde_json::json!(1)),
        Some(serde_json::json!(2)),
        Some(serde_json::json!(EVENT_FORMAT_VERSION + 1)),
        Some(serde_json::json!("3")),
    ] {
        let mut invalid = record.clone();
        if let Some(version) = version {
            invalid["format_version"] = version;
        } else {
            invalid.as_object_mut().unwrap().remove("format_version");
        }
        assert!(serde_json::from_value::<StoredEvent>(invalid).is_err());
    }


    for event in [
        Event::from(StoredEvent::new(
            1,
            DurableEvent::session(
                SessionId::from("session-1"),
                DurableEventPayload::ErrorOccurred {
                    code: 1,
                    message: "durable".into(),
                    recoverable: false,
                },
            ),
        )),
        Event::from(LiveEvent::session(
            SessionId::from("session-1"),
            LiveEventPayload::ErrorOccurred {
                code: 2,
                message: "live".into(),
                recoverable: true,
            },
        )),
    ] {
        let decoded: Event = serde_json::from_value(serde_json::to_value(&event).unwrap()).unwrap();
        assert_eq!(decoded, event);
    }
}

#[test]
fn session_started_rejects_incomplete_initial_state() {
    let missing_prompt = serde_json::json!({
        "type": "session_started",
        "working_dir": ".",
        "model_id": "model",
        "tool_selection": { "mode": "all", "except": [] }
    });

    assert!(serde_json::from_value::<DurableEventPayload>(missing_prompt).is_err());
}

#[test]
fn agent_session_spawned_accepts_missing_tool_call_id() {
    let payload = serde_json::json!({
        "type": "agent_session_spawned",
        "child_session_id": "child-1",
        "agent_name": "worker",
        "task": "run",
    });

    let decoded = serde_json::from_value::<DurableEventPayload>(payload).unwrap();
    assert!(matches!(
        decoded,
        DurableEventPayload::AgentSessionSpawned {
            tool_call_id: None,
            ..
        }
    ));
}

#[test]
fn stored_event_flat_codec_preserves_wire_keys_and_round_trips() {
    let session_id = SessionId::from("session-wire");
    let started = StoredEvent::new(
        0,
        DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::SessionStarted(SessionStarted {
                working_dir: ".".into(),
                model_id: "model".into(),
                model_override: None,
                parent: None,
                tool_selection: SessionToolSelection::default(),
                source_extension: None,
                initial_system_prompt: initial_prompt(),
            }),
        ),
    );
    let user_session = StoredEvent::new(
        1,
        DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::UserMessage {
                message_id: new_message_id(),
                text: "session".into(),
                attachments: Vec::new(),
                accepted_seq: None,
            },
        ),
    );
    let user_turn = StoredEvent::new(
        2,
        DurableEvent::turn(
            session_id.clone(),
            TurnId::from("turn-1"),
            DurableEventPayload::UserMessage {
                message_id: new_message_id(),
                text: "turn".into(),
                attachments: Vec::new(),
                accepted_seq: Some(1),
            },
        ),
    );
    let forked = StoredEvent::new(
        3,
        DurableEvent::session(
            session_id,
            DurableEventPayload::SessionForked {
                source_session_id: SessionId::from("parent"),
                source_cursor: "9".into(),
                first_user_message: Some("hi".into()),
                messages: Vec::new(),
                input_token_anchor: Some(ContextTokenAnchor {
                    context_tokens: 100,
                    model_context_window: 200,
                    covered_message_count: 0,
                }),
            },
        ),
    );

    for (stored, expected_keys) in [
        (
            &started,
            vec![
                "format_version",
                "seq",
                "id",
                "session_id",
                "timestamp",
                "payload",
            ],
        ),
        (
            &user_session,
            vec![
                "format_version",
                "seq",
                "id",
                "session_id",
                "timestamp",
                "payload",
            ],
        ),
        (
            &user_turn,
            vec![
                "format_version",
                "seq",
                "id",
                "session_id",
                "turn_id",
                "timestamp",
                "payload",
            ],
        ),
        (
            &forked,
            vec![
                "format_version",
                "seq",
                "id",
                "session_id",
                "timestamp",
                "payload",
                "input_token_anchor",
            ],
        ),
    ] {
        let json = serde_json::to_string(stored).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let object = value.as_object().unwrap();
        let mut actual_keys = object.keys().map(String::as_str).collect::<Vec<_>>();
        actual_keys.sort_unstable();
        let mut expected_sorted = expected_keys;
        expected_sorted.sort_unstable();
        assert_eq!(actual_keys, expected_sorted);
        assert_eq!(serde_json::from_str::<StoredEvent>(&json).unwrap(), *stored);
    }
}

#[test]
fn stored_event_rejects_unknown_top_level_fields() {
    let stored = StoredEvent::new(
        1,
        DurableEvent::session(SessionId::from("s1"), DurableEventPayload::TurnStarted),
    );
    let mut record = serde_json::to_value(&stored).unwrap();
    record["unexpected_field"] = serde_json::json!(true);
    assert!(serde_json::from_value::<StoredEvent>(record).is_err());
}

#[test]
fn event_round_trips_session_forked_input_token_anchor() {
    let anchor = ContextTokenAnchor {
        context_tokens: 180_000,
        model_context_window: 200_000,
        covered_message_count: 3,
    };
    let stored = StoredEvent::new(
        5,
        DurableEvent::session(
            SessionId::from("fork-event"),
            DurableEventPayload::SessionForked {
                source_session_id: SessionId::from("source"),
                source_cursor: "4".into(),
                first_user_message: Some("hello".into()),
                messages: Vec::new(),
                input_token_anchor: Some(anchor),
            },
        ),
    );
    let event = Event::from(stored);
    let json = serde_json::to_value(&event).unwrap();
    assert!(json["payload"].get("input_token_anchor").is_none());
    assert_eq!(json["input_token_anchor"]["context_tokens"], 180_000);

    let decoded: Event = serde_json::from_value(json).unwrap();
    assert_eq!(decoded, event);

    let mut misplaced = serde_json::to_value(Event::from(StoredEvent::new(
        6,
        DurableEvent::session(
            SessionId::from("fork-event"),
            DurableEventPayload::TurnStarted,
        ),
    )))
    .unwrap();
    misplaced["input_token_anchor"] = serde_json::json!({
        "context_tokens": 1,
        "model_context_window": 200_000,
        "covered_message_count": 0,
    });
    assert!(serde_json::from_value::<Event>(misplaced).is_err());
}
