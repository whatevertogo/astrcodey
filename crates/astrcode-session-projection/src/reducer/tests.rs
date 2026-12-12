use std::sync::Arc;

use astrcode_core::{
    compaction::CompactStrategy,
    event::{
        CompactionDetails, DurableEvent, DurableEventPayload, PersistedSystemPrompt, Phase,
        SessionStarted, StoredEvent, SystemPromptSource, TranscriptRewriteReason,
        transcript_prefix_fingerprint,
    },
    llm::{
        LlmMessage, LlmRole, LlmTokenUsage, TranscriptMessage, TranscriptMessageOrigin,
        provider_transcript_messages,
    },
    permission::{ApprovalDecision, ApprovalSource},
    tool::{SessionToolSelection, ToolResult},
    types::{SessionId, ToolCallId, TurnId, new_message_id},
};

use super::{
    PreparedProjectionBatch, ProjectionError, SessionReadModelProjection, SessionSummaryProjection,
    reduce, replay,
};
use crate::{AgentSessionStatus, SessionArtifactView, SessionReadModel};

#[test]
fn a_pending_input_can_only_be_settled_once_in_a_batch_or_on_replay() {
    let sid = SessionId::new("input-settlement");
    let initial = started(0, &sid);
    let model = replay(sid.clone(), std::slice::from_ref(&initial)).unwrap();
    let accepted = event(
        1,
        &sid,
        DurableEventPayload::UserInputAccepted {
            input: astrcode_core::user_input::UserInput::text_only("pending"),
        },
    );
    let discarded = event(
        2,
        &sid,
        DurableEventPayload::UserInputDiscarded {
            accepted_seq: 1,
            reason: "blocked".into(),
        },
    );
    let consumed = turn_event(
        3,
        &sid,
        &TurnId::from("later-turn"),
        DurableEventPayload::UserMessage {
            message_id: new_message_id(),
            text: "changed by hook".into(),
            attachments: vec![],
            accepted_seq: Some(1),
        },
    );
    let batch = vec![accepted.event.clone(), discarded.event.clone()];
    let mut next = model.clone();
    PreparedProjectionBatch::prepare(&model, batch.clone())
        .unwrap()
        .apply_to_model(&mut next);
    assert!(next.execution.pending_inputs.is_empty());
    assert!(next.model_context.messages.is_empty());

    let expected = ProjectionError::InputNotPending {
        seq: 3,
        accepted_seq: 1,
    };
    let mut batch = batch;
    batch.push(consumed.event.clone());
    assert_eq!(
        PreparedProjectionBatch::prepare(&model, batch).err(),
        Some(expected.clone())
    );
    let stream = [initial, accepted, discarded, consumed];
    assert_eq!(replay(sid.clone(), &stream).err(), Some(expected.clone()));
    let mut summary = SessionSummaryProjection::new(sid);
    let summary_err = stream.iter().try_for_each(|ev| summary.apply(ev)).err();
    assert_eq!(summary_err, Some(expected));
}

#[test]
fn fork_replay_accepts_missing_usage_and_validates_present_anchor() {
    let sid = SessionId::new("fork-usage");
    let base_payload = serde_json::json!({
        "type": "session_forked",
        "source_session_id": "source",
        "source_cursor": "10",
        "messages": [TranscriptMessage::plain(LlmMessage::user("inherited"))],
    });
    for (anchor, valid) in [
        (None, true),
        (Some((1, 200_000)), true),
        (Some((2, 200_000)), false),
        (Some((1, 0)), false),
    ] {
        let mut raw_payload = base_payload.clone();
        if let Some((covered_message_count, model_context_window)) = anchor {
            raw_payload["input_token_anchor"] = serde_json::json!({
                "context_tokens": 180_000,
                "model_context_window": model_context_window,
                "covered_message_count": covered_message_count,
            });
        }
        let payload = serde_json::from_value(raw_payload).unwrap();
        let stored = event(1, &sid, payload);
        let result = replay(sid.clone(), &[started(0, &sid), stored]);
        if valid {
            let model = result.unwrap();
            assert_eq!(
                model.model_context.usage.map(|usage| (
                    usage.context_tokens,
                    usage.model_context_window,
                    usage.covered_message_count,
                )),
                anchor.map(|(count, window)| (180_000, window, count)),
            );
        } else {
            assert!(matches!(
                result,
                Err(ProjectionError::InvalidForkInputTokenAnchor(1))
            ));
        }
    }
}

fn event(seq: u64, session_id: &SessionId, payload: DurableEventPayload) -> StoredEvent {
    StoredEvent::new(seq, DurableEvent::session(session_id.clone(), payload))
}

fn turn_event(
    seq: u64,
    session_id: &SessionId,
    turn_id: &TurnId,
    payload: DurableEventPayload,
) -> StoredEvent {
    StoredEvent::new(
        seq,
        DurableEvent::turn(session_id.clone(), turn_id.clone(), payload),
    )
}

fn started(seq: u64, session_id: &SessionId) -> StoredEvent {
    event(
        seq,
        session_id,
        DurableEventPayload::SessionStarted(SessionStarted {
            working_dir: "/workspace".into(),
            model_id: "model-a".into(),
            model_override: None,
            parent: None,
            tool_selection: SessionToolSelection::Only {
                names: vec!["read".into()],
            },
            source_extension: Some("agent".into()),
            initial_system_prompt: PersistedSystemPrompt {
                text: "system".into(),
                fingerprint: "fingerprint".into(),
                extra_system_prompt: Some("extra".into()),
                source: SystemPromptSource::Native,
            },
        }),
    )
}

#[test]
fn tool_settlement_validates_outcome_and_preserves_raw_request_on_replay() {
    use astrcode_core::event::ToolCallOutcome;

    let session_id = SessionId::new("settlement-contract");
    let raw = r#"{"path":"original",}"#;
    for (outcome, result, valid) in [
        (ToolCallOutcome::Completed, ToolResult::success("ok"), true),
        (
            ToolCallOutcome::Completed,
            ToolResult::error("business error"),
            true,
        ),
        (
            ToolCallOutcome::Failed,
            ToolResult::error("executor failed"),
            true,
        ),
        (
            ToolCallOutcome::Cancelled,
            ToolResult::error("cancelled"),
            true,
        ),
        (
            ToolCallOutcome::Interrupted,
            ToolResult::error("process interrupted"),
            true,
        ),
        (
            ToolCallOutcome::Failed,
            ToolResult::success("invalid"),
            false,
        ),
        (
            ToolCallOutcome::Cancelled,
            ToolResult::success("invalid"),
            false,
        ),
        (
            ToolCallOutcome::Interrupted,
            ToolResult::success("invalid"),
            false,
        ),
    ] {
        let mut projection = SessionReadModelProjection::new(session_id.clone());
        projection.apply(&started(0, &session_id)).unwrap();
        projection
            .apply(&event(
                1,
                &session_id,
                DurableEventPayload::ToolCallRequested {
                    provider_call_id: "call".to_owned(),
                    call_id: "call".into(),
                    tool_name: "read".into(),
                    arguments: raw.into(),
                },
            ))
            .unwrap();
        let before = projection.clone().into_model().unwrap();
        let applied = projection.apply(&event(
            2,
            &session_id,
            DurableEventPayload::ToolCallSettled {
                call_id: "call".into(),
                outcome,
                result,
            },
        ));
        if valid {
            applied.unwrap();
            let model = projection.clone().into_model().unwrap();
            assert!(model.execution.pending_tool_calls.is_empty());
            let astrcode_core::llm::LlmContent::ToolCall {
                arguments,
                raw_arguments,
                ..
            } = &model.model_context.messages[0].message.content[0]
            else {
                panic!("missing request")
            };
            assert_eq!(arguments["path"], "original");
            assert_eq!(raw_arguments.as_deref(), Some(raw));
        } else {
            assert_eq!(applied, Err(ProjectionError::InvalidToolCallSettlement(2)));
            assert_eq!(projection.clone().into_model().unwrap(), before);
        }
    }

    let mut projection = SessionReadModelProjection::new(session_id.clone());
    projection.apply(&started(0, &session_id)).unwrap();
    projection
        .apply(&event(
            1,
            &session_id,
            DurableEventPayload::ToolCallRequested {
                provider_call_id: "call".to_owned(),
                call_id: "call".into(),
                tool_name: "read".into(),
                arguments: raw.into(),
            },
        ))
        .unwrap();
    let before = projection.clone().into_model().unwrap();
    let settlement = event(
        2,
        &session_id,
        DurableEventPayload::ToolCallSettled {
            call_id: "call".into(),
            outcome: ToolCallOutcome::Completed,
            result: ToolResult::success("result"),
        },
    );
    assert!(matches!(
        PreparedProjectionBatch::prepare(
            &before,
            vec![settlement.event.clone(), settlement.event.clone()],
        ),
        Err(ProjectionError::UnmatchedToolCallSettlement(3))
    ));
    projection.apply(&settlement).unwrap();
    let model = projection.clone().into_model().unwrap();
    for call_id in ["call", "unknown"] {
        assert_eq!(
            projection.apply(&event(
                3,
                &session_id,
                DurableEventPayload::ToolCallSettled {
                    call_id: call_id.into(),
                    outcome: ToolCallOutcome::Completed,
                    result: ToolResult::success("duplicate or orphan"),
                },
            )),
            Err(ProjectionError::UnmatchedToolCallSettlement(3))
        );
        assert_eq!(projection.clone().into_model().unwrap(), model);
    }
}

#[test]
fn prepared_batches_update_in_place_and_validate_rewrites_against_prior_batch_events() {
    let session_id = SessionId::new("session-prepared-batch");
    let mut current = Arc::new(
        replay(
            session_id.clone(),
            &[
                started(0, &session_id),
                event(
                    1,
                    &session_id,
                    DurableEventPayload::UserMessage {
                        message_id: new_message_id(),
                        text: "history".into(),
                        attachments: vec![],
                        accepted_seq: None,
                    },
                ),
            ],
        )
        .unwrap(),
    );
    let initial_model = Arc::as_ptr(&current);

    let invalid = started(2, &session_id).event;
    assert!(matches!(
        PreparedProjectionBatch::prepare(current.as_ref(), vec![invalid]),
        Err(ProjectionError::DuplicateSessionStarted(2))
    ));
    assert!(std::ptr::eq(initial_model, Arc::as_ptr(&current)));

    let prepared = PreparedProjectionBatch::prepare(
        current.as_ref(),
        vec![DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::ModelIdChanged {
                model_id: "model-b".into(),
            },
        )],
    )
    .unwrap();
    assert_eq!(prepared.first_seq(), 2);
    prepared.apply(&mut current);
    assert!(
        std::ptr::eq(initial_model, Arc::as_ptr(&current)),
        "an unshared projection should be updated without cloning the full model"
    );
    assert_eq!(current.identity.model_id, "model-b");

    let old_snapshot = Arc::clone(&current);
    let prepared = PreparedProjectionBatch::prepare(
        current.as_ref(),
        vec![DurableEvent::session(
            session_id,
            DurableEventPayload::ModelIdChanged {
                model_id: "model-c".into(),
            },
        )],
    )
    .unwrap();
    prepared.apply(&mut current);

    assert!(!std::ptr::eq(
        Arc::as_ptr(&old_snapshot),
        Arc::as_ptr(&current)
    ));
    assert_eq!(old_snapshot.identity.model_id, "model-b");
    assert_eq!(old_snapshot.stats.last_seq, 2);
    assert_eq!(current.identity.model_id, "model-c");
    assert_eq!(current.stats.last_seq, 3);

    drop(old_snapshot);
    let user = DurableEvent::session(
        current.identity.session_id.clone(),
        DurableEventPayload::UserMessage {
            message_id: new_message_id(),
            text: "new prefix".into(),
            attachments: Vec::new(),
            accepted_seq: None,
        },
    );
    let mut expected = current.as_ref().clone();
    reduce(&StoredEvent::new(4, user.clone()), &mut expected).unwrap();
    let rewrite = DurableEvent::session(
        current.identity.session_id.clone(),
        DurableEventPayload::TranscriptRewritten {
            source_seq: 4,
            source_fingerprint: prefix_fingerprint(&expected, 4),
            messages: vec![TranscriptMessage::plain(LlmMessage::user("summary"))],
            reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                trigger: "manual".into(),
                pre_tokens: 100,
                post_tokens: 10,
                summary: "summary".into(),
                transcript_path: None,
                strategy: CompactStrategy::Manual {
                    keep_recent_turns: None,
                },
            }),
        },
    );
    let prepared = PreparedProjectionBatch::prepare(current.as_ref(), vec![user, rewrite]).unwrap();
    let before_rewrite = Arc::as_ptr(&current);
    prepared.apply(&mut current);

    assert!(std::ptr::eq(before_rewrite, Arc::as_ptr(&current)));
    assert_eq!(current.stats.last_seq, 5);
    assert_eq!(current.model_context.messages.len(), 1);
    assert_eq!(
        current.model_context.messages[0]
            .message
            .joined_display_text("\n"),
        "summary"
    );
}

#[test]
fn transcript_rewrite_does_not_change_active_execution_state() {
    let session_id = SessionId::new("session-active-compaction");
    let turn_id = TurnId::new("turn-active");
    let mut model = replay(
        session_id.clone(),
        &[
            started(0, &session_id),
            turn_event(1, &session_id, &turn_id, DurableEventPayload::TurnStarted),
        ],
    )
    .unwrap();
    let fingerprint = prefix_fingerprint(&model, 1);

    reduce(
        &turn_event(
            2,
            &session_id,
            &turn_id,
            DurableEventPayload::TranscriptRewritten {
                source_seq: 1,
                source_fingerprint: fingerprint,
                messages: vec![TranscriptMessage::plain(LlmMessage::user("summary"))],
                reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                    trigger: "auto_threshold".into(),
                    pre_tokens: 100,
                    post_tokens: 10,
                    summary: "summary".into(),
                    transcript_path: None,
                    strategy: CompactStrategy::Auto,
                }),
            },
        ),
        &mut model,
    )
    .unwrap();

    assert_eq!(model.execution.phase, Phase::Thinking);
    assert_eq!(model.execution.unsettled_turn_id.as_ref(), Some(&turn_id));
}

#[test]
fn projection_builds_complete_grouped_state_and_evolves_transcript() {
    let session_id = SessionId::new("session-1");
    let call_id = ToolCallId::new("call-1");
    let events = vec![
        started(0, &session_id),
        event(
            1,
            &session_id,
            DurableEventPayload::UserMessage {
                message_id: new_message_id(),
                text: "inspect".into(),
                attachments: vec![],
                accepted_seq: None,
            },
        ),
        event(
            2,
            &session_id,
            DurableEventPayload::AssistantMessage {
                message_id: new_message_id(),
                text: "checking".into(),
                reasoning_content: Some("reasoning".into()),
                thinking_blocks: Vec::new(),
                outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
            },
        ),
        event(
            3,
            &session_id,
            DurableEventPayload::ToolCallRequested {
                provider_call_id: "provider-call".to_owned(),
                call_id: call_id.clone(),
                tool_name: "read".into(),
                arguments: (serde_json::json!({"path": "README.md"})).to_string(),
            },
        ),
        event(
            4,
            &session_id,
            DurableEventPayload::ToolCallSettled {
                call_id,
                result: ToolResult::success("contents"),
                outcome: astrcode_core::event::ToolCallOutcome::Completed,
            },
        ),
        event(
            5,
            &session_id,
            DurableEventPayload::RecapGenerated {
                text: "recap".into(),
                source: "manual".into(),
            },
        ),
        event(
            6,
            &session_id,
            DurableEventPayload::TurnEnded {
                reason: astrcode_core::event::TurnEndReason::Completed {
                    finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                },
            },
        ),
        event(
            7,
            &session_id,
            DurableEventPayload::TokenUsageRecorded {
                usage: LlmTokenUsage {
                    total_tokens: Some(100),
                    ..Default::default()
                },
                model_context_window: 1_000,
            },
        ),
    ];

    let mut model = replay(session_id.clone(), &events).unwrap();

    assert_eq!(model.identity.session_id, session_id);
    assert_eq!(model.identity.working_dir, "/workspace");
    assert_eq!(model.identity.model_id, "model-a");
    assert_eq!(model.system_prompt.text, "system");
    assert_eq!(model.system_prompt.extra.as_deref(), Some("extra"));
    assert_eq!(model.stats.last_seq, 7);
    assert_eq!(model.stats.event_count, events.len());
    assert_eq!(model.model_context.messages.len(), 3);
    assert_eq!(model.model_context.messages[0].message.role, LlmRole::User);
    assert_eq!(
        model.model_context.messages[1].message.role,
        LlmRole::Assistant
    );
    assert_eq!(model.model_context.messages[2].message.role, LlmRole::Tool);
    assert!(matches!(
        model.presentation.artifacts.as_slice(),
        [SessionArtifactView::Recap {
            id,
            text,
            source,
            seq: 5,
        }] if id == &events[5].id.to_string() && text == "recap" && source == "manual"
    ));
    assert!(model.execution.pending_tool_calls.is_empty());
    assert_eq!(model.cursor(), "7");
    assert!(model.model_context.usage.is_some());
    assert_eq!(
        model.to_summary().first_user_message.as_deref(),
        Some("inspect")
    );

    reduce(
        &event(
            8,
            &session_id,
            DurableEventPayload::UserMessage {
                message_id: new_message_id(),
                text: "concurrent tail".into(),
                attachments: vec![],
                accepted_seq: None,
            },
        ),
        &mut model,
    )
    .unwrap();
    reduce(
        &event(
            9,
            &session_id,
            DurableEventPayload::RecapGenerated {
                text: "tail artifact".into(),
                source: "manual".into(),
            },
        ),
        &mut model,
    )
    .unwrap();
    reduce(
        &event(
            10,
            &session_id,
            DurableEventPayload::TranscriptRewritten {
                source_seq: 7,
                source_fingerprint: prefix_fingerprint(&model, 7),
                messages: vec![
                    TranscriptMessage::plain(LlmMessage::user(
                        "<compact_summary>summary</compact_summary>",
                    )),
                    TranscriptMessage {
                        message: LlmMessage::user("retained aborted context"),
                        message_id: None,
                        origin: Some(TranscriptMessageOrigin::TurnAborted),
                    },
                ],
                reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                    trigger: "manual".into(),
                    pre_tokens: 100,
                    post_tokens: 10,
                    summary: "summary".into(),
                    transcript_path: None,
                    strategy: CompactStrategy::Manual {
                        keep_recent_turns: None,
                    },
                }),
            },
        ),
        &mut model,
    )
    .unwrap();
    assert_eq!(model.model_context.messages.len(), 3);
    assert!(
        model.model_context.messages[0]
            .message
            .joined_display_text("\n")
            .contains("summary")
    );
    assert!(
        model.model_context.messages[2]
            .message
            .joined_display_text("\n")
            .contains("concurrent tail")
    );
    assert_eq!(
        model.model_context.messages[1].origin,
        Some(TranscriptMessageOrigin::TurnAborted)
    );
    assert!(matches!(
        model.presentation.artifacts.as_slice(),
        [SessionArtifactView::Recap {
            text,
            source,
            seq: 9,
            ..
        }] if text == "tail artifact" && source == "manual"
    ));
    assert!(model.model_context.usage.is_none());
    assert!(matches!(
        model.model_context.compactions.as_slice(),
        [compaction]
            if compaction.source_seq == 7
                && compaction.seq == 10
                && compaction.summary == "summary"
    ));
    assert_eq!(model.first_user_message(), Some("inspect"));
}

#[test]
fn projection_event_family_matrix_preserves_identity_execution_and_lineage() {
    let session_id = SessionId::new("session-matrix");
    let turn_id = TurnId::new("turn-a");
    let other_turn_id = TurnId::new("turn-b");
    let first_call_id = ToolCallId::new("call-b");
    let second_call_id = ToolCallId::new("call-a");
    let completed_child_id = SessionId::new("child-completed");
    let failed_child_id = SessionId::new("child-failed");
    let mut projection = SessionReadModelProjection::new(session_id.clone());

    let events = vec![
        started(0, &session_id),
        event(
            1,
            &session_id,
            DurableEventPayload::ModelIdChanged {
                model_id: "model-b".into(),
            },
        ),
        event(
            2,
            &session_id,
            DurableEventPayload::SessionToolsConfigured {
                selection: SessionToolSelection::All {
                    except: vec!["write".into()],
                },
            },
        ),
        event(
            3,
            &session_id,
            DurableEventPayload::SystemPromptConfigured(
                astrcode_core::event::PersistedSystemPrompt {
                    text: "replacement system".into(),
                    fingerprint: "replacement fingerprint".into(),
                    extra_system_prompt: None,
                    source: SystemPromptSource::Inherited,
                },
            ),
        ),
        event(
            4,
            &session_id,
            DurableEventPayload::AgentSessionSpawned {
                child_session_id: completed_child_id.clone(),
                agent_name: "researcher".into(),
                task: "inspect".into(),
                tool_selection: None,
                tool_call_id: Some(ToolCallId::new("agent-call-completed")),
            },
        ),
        event(
            5,
            &session_id,
            DurableEventPayload::AgentSessionSettled {
                child_session_id: completed_child_id.clone(),
                outcome: astrcode_core::event::AgentSessionOutcome::Completed {
                    summary: "done".into(),
                },
            },
        ),
        event(
            6,
            &session_id,
            DurableEventPayload::AgentSessionSpawned {
                child_session_id: failed_child_id.clone(),
                agent_name: "reviewer".into(),
                task: "review".into(),
                tool_selection: None,
                tool_call_id: Some(ToolCallId::new("agent-call-failed")),
            },
        ),
        event(
            7,
            &session_id,
            DurableEventPayload::AgentSessionSettled {
                child_session_id: failed_child_id.clone(),
                outcome: astrcode_core::event::AgentSessionOutcome::Failed {
                    error: "failed".into(),
                },
            },
        ),
        turn_event(8, &session_id, &turn_id, DurableEventPayload::TurnStarted),
        turn_event(
            9,
            &session_id,
            &turn_id,
            DurableEventPayload::UserMessage {
                message_id: new_message_id(),
                text: "matrix prompt".into(),
                attachments: vec![],
                accepted_seq: None,
            },
        ),
        turn_event(
            10,
            &session_id,
            &turn_id,
            DurableEventPayload::AssistantMessage {
                message_id: new_message_id(),
                text: "running tools".into(),
                reasoning_content: None,
                thinking_blocks: Vec::new(),
                outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
            },
        ),
        turn_event(
            11,
            &session_id,
            &turn_id,
            DurableEventPayload::ToolCallRequested {
                provider_call_id: "provider-call".to_owned(),
                call_id: first_call_id.clone(),
                tool_name: "read-b".into(),
                arguments: (serde_json::json!({})).to_string(),
            },
        ),
        turn_event(
            12,
            &session_id,
            &turn_id,
            DurableEventPayload::ToolCallRequested {
                provider_call_id: "provider-call".to_owned(),
                call_id: second_call_id.clone(),
                tool_name: "read-a".into(),
                arguments: (serde_json::json!({})).to_string(),
            },
        ),
        turn_event(
            13,
            &session_id,
            &turn_id,
            DurableEventPayload::ToolApprovalRequested {
                call_id: first_call_id.clone(),
                tool_name: "read-b".into(),
                prompt: "approve read-b".into(),
                rule_key: Some("read-b:*".into()),
                source: ApprovalSource::Core,
                arguments: serde_json::json!({}),
            },
        ),
    ];
    for event in &events {
        projection.apply(event).unwrap();
    }

    let pending = projection.clone().into_model().unwrap();
    assert_eq!(pending.identity.model_id, "model-b");
    assert_eq!(
        pending.identity.tool_selection,
        SessionToolSelection::All {
            except: vec!["write".into()]
        }
    );
    assert_eq!(pending.system_prompt.text, "replacement system");
    assert_eq!(pending.system_prompt.source, SystemPromptSource::Inherited);
    assert_eq!(pending.execution.phase, Phase::CallingTool);
    assert_eq!(pending.execution.unsettled_turn_id.as_ref(), Some(&turn_id));
    assert_eq!(
        pending
            .tool_calls_needing_interruption()
            .into_iter()
            .map(|call| call.call_id)
            .collect::<Vec<_>>(),
        vec![first_call_id.to_string(), second_call_id.to_string()]
    );
    let mut tail_only = pending.clone();
    tail_only.execution.pending_tool_calls.clear();
    assert_eq!(
        tail_only
            .tool_calls_needing_interruption()
            .into_iter()
            .map(|call| call.call_id)
            .collect::<Vec<_>>(),
        vec![first_call_id.to_string(), second_call_id.to_string()]
    );
    assert_eq!(
        pending
            .execution
            .pending_tool_approvals
            .get(&first_call_id)
            .map(|approval| approval.prompt.as_str()),
        Some("approve read-b")
    );

    let terminal_events = vec![
        turn_event(
            14,
            &session_id,
            &turn_id,
            DurableEventPayload::ToolApprovalResolved {
                call_id: first_call_id.clone(),
                decision: ApprovalDecision::AllowOnce,
                detail: None,
            },
        ),
        turn_event(
            15,
            &session_id,
            &turn_id,
            DurableEventPayload::ToolCallSettled {
                call_id: first_call_id,
                outcome: astrcode_core::event::ToolCallOutcome::Failed,
                result: astrcode_core::tool::ToolResult::error("read failed")
                    .with_metadata(Default::default())
                    .with_duration_ms(Some(1)),
            },
        ),
        turn_event(
            16,
            &session_id,
            &turn_id,
            DurableEventPayload::ToolCallSettled {
                call_id: second_call_id,
                outcome: astrcode_core::event::ToolCallOutcome::Cancelled,
                result: astrcode_core::tool::ToolResult::error("Tool cancelled: interrupted")
                    .with_duration_ms(Some(2)),
            },
        ),
        turn_event(
            17,
            &session_id,
            &turn_id,
            DurableEventPayload::TurnAbortedContext,
        ),
        turn_event(
            18,
            &session_id,
            &other_turn_id,
            DurableEventPayload::TurnEnded {
                reason: astrcode_core::event::TurnEndReason::Completed {
                    finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                },
            },
        ),
    ];
    for event in &terminal_events {
        projection.apply(event).unwrap();
    }

    let before_matching_completion = projection.clone().into_model().unwrap();
    assert_eq!(before_matching_completion.execution.phase, Phase::Thinking);
    assert_eq!(
        before_matching_completion
            .execution
            .unsettled_turn_id
            .as_ref(),
        Some(&turn_id)
    );
    assert!(
        before_matching_completion
            .execution
            .pending_tool_calls
            .is_empty()
    );
    assert!(
        before_matching_completion
            .execution
            .pending_tool_approvals
            .is_empty()
    );
    assert_eq!(
        before_matching_completion.agent_sessions[0].status,
        AgentSessionStatus::Completed
    );
    assert_eq!(
        before_matching_completion.agent_sessions[0]
            .summary
            .as_deref(),
        Some("done")
    );
    assert_eq!(
        before_matching_completion.agent_sessions[1].status,
        AgentSessionStatus::Failed
    );
    assert_eq!(
        before_matching_completion.agent_sessions[1]
            .error
            .as_deref(),
        Some("failed")
    );
    assert_eq!(
        before_matching_completion.model_context.messages[2..]
            .iter()
            .map(|message| message.origin)
            .collect::<Vec<_>>(),
        vec![
            Some(TranscriptMessageOrigin::ToolCallFailed),
            Some(TranscriptMessageOrigin::ToolCallCancelled),
            Some(TranscriptMessageOrigin::TurnAborted),
        ]
    );

    projection
        .apply(&turn_event(
            19,
            &session_id,
            &turn_id,
            DurableEventPayload::TurnEnded {
                reason: astrcode_core::event::TurnEndReason::Completed {
                    finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                },
            },
        ))
        .unwrap();
    let completed = projection.into_model().unwrap();
    assert_eq!(completed.execution.phase, Phase::Idle);
    assert_eq!(completed.execution.unsettled_turn_id, None);

    let fork_id = SessionId::new("session-fork-matrix");
    let fork = replay(
        fork_id.clone(),
        &[
            started(0, &fork_id),
            event(
                1,
                &fork_id,
                DurableEventPayload::SessionForked {
                    input_token_anchor: None,
                    source_session_id: session_id,
                    source_cursor: "19".into(),
                    first_user_message: completed.first_user_message().map(str::to_owned),
                    messages: completed
                        .model_context
                        .messages
                        .iter()
                        .map(|entry| TranscriptMessage {
                            message: (*entry.message).clone(),
                            message_id: entry.message_id.clone(),
                            origin: entry.origin,
                        })
                        .collect(),
                },
            ),
        ],
    )
    .unwrap();
    assert_eq!(fork.first_user_message(), Some("matrix prompt"));
    assert_eq!(
        fork.model_context.messages[2..]
            .iter()
            .map(|message| message.origin)
            .collect::<Vec<_>>(),
        vec![
            Some(TranscriptMessageOrigin::ToolCallFailed),
            Some(TranscriptMessageOrigin::ToolCallCancelled),
            Some(TranscriptMessageOrigin::TurnAborted),
        ]
    );
}

#[test]
fn projection_rejects_invalid_stream_shapes_without_mutating_valid_state() {
    let session_id = SessionId::new("session-1");
    let other_session_id = SessionId::new("session-2");

    let empty = SessionReadModelProjection::new(session_id.clone());
    assert!(matches!(
        empty.into_model(),
        Err(ProjectionError::MissingSessionStarted(_))
    ));

    let mut projection = SessionReadModelProjection::new(session_id.clone());
    assert_eq!(
        projection.apply(&event(0, &session_id, DurableEventPayload::TurnStarted)),
        Err(ProjectionError::InvalidFirstEvent)
    );
    assert_eq!(
        projection.apply(&started(1, &session_id)),
        Err(ProjectionError::InvalidFirstSequence(1))
    );

    projection.apply(&started(0, &session_id)).unwrap();
    assert!(matches!(
        projection.apply(&event(
            1,
            &other_session_id,
            DurableEventPayload::TurnStarted
        )),
        Err(ProjectionError::SessionMismatch { .. })
    ));
    assert!(matches!(
        projection.apply(&event(
            1,
            &session_id,
            DurableEventPayload::TranscriptRewritten {
                source_seq: 1,
                source_fingerprint: String::new(),
                messages: vec![TranscriptMessage::plain(LlmMessage::user("future rewrite"))],
                reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                    trigger: "manual".into(),
                    pre_tokens: 10,
                    post_tokens: 5,
                    summary: "future".into(),
                    transcript_path: None,
                    strategy: CompactStrategy::Manual {
                        keep_recent_turns: None,
                    },
                }),
            }
        )),
        Err(ProjectionError::InvalidTranscriptRewriteSource { .. })
    ));
    assert_eq!(
        projection.apply(&event(2, &session_id, DurableEventPayload::TurnStarted)),
        Err(ProjectionError::NonContiguousSequence {
            expected: 1,
            actual: 2,
        })
    );
    assert_eq!(
        projection.apply(&started(1, &session_id)),
        Err(ProjectionError::DuplicateSessionStarted(1))
    );
    assert_eq!(projection.clone().into_model().unwrap().stats.last_seq, 0);

    let mut exhausted = projection.into_model().unwrap();
    exhausted.stats.last_seq = u64::MAX;
    assert_eq!(
        reduce(
            &event(u64::MAX, &session_id, DurableEventPayload::TurnStarted),
            &mut exhausted,
        ),
        Err(ProjectionError::SequenceOverflow)
    );
}

// ── TranscriptRewritten source_fingerprint 乐观并发校验 ──

/// 与被测的 `model_context::validate_rewrite_fingerprint` 走同一归一化原语，只保留
/// 「前缀 = `updated_seq <= source_seq`」这一划分，用于交叉验证指纹校验路径。
fn prefix_fingerprint(model: &SessionReadModel, source_seq: u64) -> String {
    let prefix: Vec<LlmMessage> = provider_transcript_messages(
        model
            .model_context
            .messages
            .iter()
            .filter(|message| message.updated_seq <= source_seq)
            .map(|message| TranscriptMessage::plain((*message.message).clone()))
            .collect(),
    )
    .into_iter()
    .map(|entry| entry.message)
    .collect();
    transcript_prefix_fingerprint(&model.system_prompt.text, &prefix).unwrap()
}

fn rewrite_event(
    seq: u64,
    session_id: &SessionId,
    source_seq: u64,
    source_fingerprint: String,
    summary: &str,
) -> StoredEvent {
    event(
        seq,
        session_id,
        DurableEventPayload::TranscriptRewritten {
            source_seq,
            source_fingerprint,
            messages: vec![TranscriptMessage::plain(LlmMessage::user(summary))],
            reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                trigger: "manual".into(),
                pre_tokens: 100,
                post_tokens: 10,
                summary: summary.into(),
                transcript_path: None,
                strategy: CompactStrategy::Manual {
                    keep_recent_turns: None,
                },
            }),
        },
    )
}

fn user_message(seq: u64, session_id: &SessionId, text: &str) -> StoredEvent {
    event(
        seq,
        session_id,
        DurableEventPayload::UserMessage {
            message_id: new_message_id(),
            text: text.into(),
            attachments: vec![],
            accepted_seq: None,
        },
    )
}

fn assistant_message(seq: u64, session_id: &SessionId, text: &str) -> StoredEvent {
    event(
        seq,
        session_id,
        DurableEventPayload::AssistantMessage {
            message_id: new_message_id(),
            text: text.into(),
            reasoning_content: None,
            thinking_blocks: Vec::new(),
            outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
        },
    )
}

#[test]
fn transcript_rewrite_with_stale_fingerprint_is_rejected_without_mutation() {
    let session_id = SessionId::new("session-fp-stale");
    let mut model = replay(
        session_id.clone(),
        &[
            started(0, &session_id),
            user_message(1, &session_id, "old user"),
            assistant_message(2, &session_id, "old answer"),
        ],
    )
    .unwrap();

    let result = reduce(
        &rewrite_event(3, &session_id, 2, "deadbeefdeadbeef".into(), "summary"),
        &mut model,
    );
    assert!(matches!(
        result,
        Err(ProjectionError::TranscriptRewriteSourceFingerprintMismatch { source_seq: 2, .. })
    ));
    assert_eq!(model.model_context.messages.len(), 2);
    assert_eq!(model.stats.last_seq, 2);
}

#[test]
fn consecutive_rewrites_validate_against_updated_prefix() {
    let session_id = SessionId::new("session-fp-chain");
    let mut model = replay(
        session_id.clone(),
        &[
            started(0, &session_id),
            user_message(1, &session_id, "user 1"),
            assistant_message(2, &session_id, "answer 1"),
            user_message(3, &session_id, "user 2"),
            assistant_message(4, &session_id, "answer 2"),
        ],
    )
    .unwrap();

    let first_fingerprint = prefix_fingerprint(&model, 2);
    reduce(
        &rewrite_event(5, &session_id, 2, first_fingerprint.clone(), "summary 1"),
        &mut model,
    )
    .unwrap();

    // 第二次 rewrite 的前缀包含第一次的输出（锚定在 source_seq=2）。
    let second_fingerprint = prefix_fingerprint(&model, 4);
    assert_ne!(first_fingerprint, second_fingerprint);
    reduce(
        &rewrite_event(6, &session_id, 4, second_fingerprint, "summary 2"),
        &mut model,
    )
    .unwrap();

    let texts: Vec<String> = model
        .model_context
        .messages
        .iter()
        .map(|message| message.message.joined_display_text("\n"))
        .collect();
    assert_eq!(texts, ["summary 2"]);

    // 第一次的指纹对已改写前缀失效。
    let mut replayed = replay(
        session_id.clone(),
        &[
            started(0, &session_id),
            user_message(1, &session_id, "user 1"),
            assistant_message(2, &session_id, "answer 1"),
            user_message(3, &session_id, "user 2"),
            assistant_message(4, &session_id, "answer 2"),
        ],
    )
    .unwrap();
    reduce(
        &rewrite_event(5, &session_id, 2, first_fingerprint.clone(), "summary 1"),
        &mut replayed,
    )
    .unwrap();
    assert!(matches!(
        reduce(
            &rewrite_event(6, &session_id, 4, first_fingerprint, "summary 2"),
            &mut replayed,
        ),
        Err(ProjectionError::TranscriptRewriteSourceFingerprintMismatch { source_seq: 4, .. })
    ));
}

#[test]
fn summary_projection_matches_read_model_and_repair_checks_match_interruption_list() {
    let session_id = SessionId::new("summary-parity");
    let turn_id = TurnId::from("turn-1");
    let events = vec![
        started(0, &session_id),
        turn_event(1, &session_id, &turn_id, DurableEventPayload::TurnStarted),
        user_message(2, &session_id, "first prompt"),
        event(
            3,
            &session_id,
            DurableEventPayload::ModelIdChanged {
                model_id: "model-b".into(),
            },
        ),
        turn_event(
            4,
            &session_id,
            &turn_id,
            DurableEventPayload::ToolCallRequested {
                provider_call_id: "call-1".into(),
                call_id: "call-1".into(),
                tool_name: "read".into(),
                arguments: "{}".into(),
            },
        ),
    ];

    let mut summary_proj = SessionSummaryProjection::new(session_id.clone());
    for ev in &events {
        summary_proj.apply(ev).unwrap();
    }
    let model = replay(session_id.clone(), &events).unwrap();
    assert_eq!(summary_proj.into_summary().unwrap(), model.to_summary());
    assert!(model.needs_startup_repair());

    // After settling the tool call and ending the turn cleanly, startup repair is no longer needed.
    let mut idle_model = model;
    reduce(
        &turn_event(
            5,
            &session_id,
            &turn_id,
            DurableEventPayload::ToolCallSettled {
                call_id: "call-1".into(),
                outcome: astrcode_core::event::ToolCallOutcome::Completed,
                result: ToolResult::success("ok"),
            },
        ),
        &mut idle_model,
    )
    .unwrap();
    reduce(
        &turn_event(
            6,
            &session_id,
            &turn_id,
            DurableEventPayload::TurnEnded {
                reason: astrcode_core::event::TurnEndReason::Completed {
                    finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                },
            },
        ),
        &mut idle_model,
    )
    .unwrap();
    assert!(idle_model.tool_calls_needing_interruption().is_empty());
    assert!(!idle_model.needs_startup_repair());
}

#[test]
fn duplicate_tool_call_request_in_unanswered_tail_is_rejected_on_prepare_reduce_and_replay() {
    let session_id = SessionId::new("tail-duplicate-tool-call");
    let turn_id = TurnId::from("turn-1");
    let call_id = ToolCallId::new("call-tail");
    let request = DurableEventPayload::ToolCallRequested {
        provider_call_id: "provider-call".into(),
        call_id: call_id.clone(),
        tool_name: "read".into(),
        arguments: "{}".into(),
    };
    let history = vec![
        started(0, &session_id),
        turn_event(1, &session_id, &turn_id, DurableEventPayload::TurnStarted),
        turn_event(2, &session_id, &turn_id, request.clone()),
        // Closing the turn clears `execution.pending_tool_calls` while leaving the unanswered
        // tool call at the tail of `model_context`.
        turn_event(
            3,
            &session_id,
            &turn_id,
            DurableEventPayload::TurnEnded {
                reason: astrcode_core::event::TurnEndReason::Interrupted {
                    reason: "process interrupted".into(),
                },
            },
        ),
    ];

    let mut model = replay(session_id.clone(), &history).unwrap();
    assert!(model.execution.pending_tool_calls.is_empty());
    assert!(
        model
            .model_context
            .has_tail_unanswered_tool_call(call_id.as_str())
    );

    let duplicate = event(4, &session_id, request);
    assert_eq!(
        PreparedProjectionBatch::prepare(&model, vec![duplicate.event.clone()]).err(),
        Some(ProjectionError::ToolCallAlreadyPending(4))
    );
    assert_eq!(
        reduce(&duplicate, &mut model),
        Err(ProjectionError::ToolCallAlreadyPending(4))
    );

    let mut full_stream = history;
    full_stream.push(duplicate);
    assert_eq!(
        replay(session_id, &full_stream).err(),
        Some(ProjectionError::ToolCallAlreadyPending(4))
    );
}

#[test]
fn prepare_batch_enforces_turn_end_and_tail_window_invariants_matching_replay() {
    use astrcode_core::event::{ToolCallOutcome, TurnCompletionReason, TurnEndReason};

    let session_id = SessionId::new("batch-tail-parity");
    let turn_id = TurnId::from("turn-1");
    let initial = started(0, &session_id);
    let model = replay(session_id.clone(), std::slice::from_ref(&initial)).unwrap();

    let request = |call_id: &str| {
        DurableEvent::turn(
            session_id.clone(),
            turn_id.clone(),
            DurableEventPayload::ToolCallRequested {
                provider_call_id: call_id.into(),
                call_id: ToolCallId::new(call_id),
                tool_name: "read".into(),
                arguments: "{}".into(),
            },
        )
    };
    let settle = |call_id: &str| {
        DurableEvent::turn(
            session_id.clone(),
            turn_id.clone(),
            DurableEventPayload::ToolCallSettled {
                call_id: ToolCallId::new(call_id),
                outcome: ToolCallOutcome::Completed,
                result: ToolResult::success("ok"),
            },
        )
    };
    let turn_ended = DurableEvent::turn(
        session_id.clone(),
        turn_id.clone(),
        DurableEventPayload::TurnEnded {
            reason: TurnEndReason::Completed {
                finish_reason: TurnCompletionReason::Stop,
            },
        },
    );
    let user_hi = DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::UserMessage {
            message_id: new_message_id(),
            text: "hi".into(),
            attachments: vec![],
            accepted_seq: None,
        },
    );

    // TurnEnded clears execution.pending_tool_calls and UserMessage closes the tail window,
    // so settling c1 afterwards must be rejected by both prepare() and replay().
    let invalid_batch = vec![
        request("c1"),
        turn_ended.clone(),
        user_hi.clone(),
        settle("c1"),
    ];
    assert_eq!(
        PreparedProjectionBatch::prepare(&model, invalid_batch.clone()).err(),
        Some(ProjectionError::UnmatchedToolCallSettlement(4))
    );
    let mut invalid_stream = vec![initial.clone()];
    invalid_stream.extend(
        invalid_batch
            .into_iter()
            .enumerate()
            .map(|(idx, ev)| StoredEvent::new((idx + 1) as u64, ev)),
    );
    assert_eq!(
        replay(session_id.clone(), &invalid_stream).err(),
        Some(ProjectionError::UnmatchedToolCallSettlement(4))
    );

    // Once TurnEnded + UserMessage close the previous turn/tail, reusing call_id "c1"
    // in a subsequent request + settlement must be accepted by both prepare() and replay().
    let valid_reuse_batch = vec![
        request("c1"),
        turn_ended,
        user_hi,
        request("c1"),
        settle("c1"),
    ];
    let prepared = PreparedProjectionBatch::prepare(&model, valid_reuse_batch.clone()).unwrap();
    let mut from_batch = model.clone();
    prepared.apply_to_model(&mut from_batch);

    let mut valid_stream = vec![initial];
    valid_stream.extend(
        valid_reuse_batch
            .into_iter()
            .enumerate()
            .map(|(idx, ev)| StoredEvent::new((idx + 1) as u64, ev)),
    );
    let from_replay = replay(session_id, &valid_stream).unwrap();
    assert_eq!(from_batch, from_replay);
    assert!(from_batch.execution.pending_tool_calls.is_empty());
    assert!(
        from_batch
            .model_context
            .tail_unanswered_tool_calls()
            .is_empty()
    );
}

#[test]
fn message_ids_survive_projection_coalescing_and_fork() {
    use astrcode_core::types::MessageId;

    let session_id = SessionId::new("session-msg-ids");
    let turn_id = TurnId::new("turn-1");
    let u1 = MessageId::new("msg-u1");
    let a1 = MessageId::new("msg-a1");
    let a2 = MessageId::new("msg-a2");

    let events = vec![
        started(0, &session_id),
        turn_event(
            1,
            &session_id,
            &turn_id,
            DurableEventPayload::UserMessage {
                message_id: u1.clone(),
                text: "hello".into(),
                attachments: Vec::new(),
                accepted_seq: None,
            },
        ),
        turn_event(
            2,
            &session_id,
            &turn_id,
            DurableEventPayload::AssistantMessage {
                message_id: a1.clone(),
                text: "checking".into(),
                reasoning_content: None,
                thinking_blocks: Vec::new(),
                outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
            },
        ),
        turn_event(
            3,
            &session_id,
            &turn_id,
            DurableEventPayload::ToolCallRequested {
                provider_call_id: "p1".into(),
                call_id: ToolCallId::new("c1"),
                tool_name: "read".into(),
                arguments: serde_json::json!({}).to_string(),
            },
        ),
        turn_event(
            4,
            &session_id,
            &turn_id,
            DurableEventPayload::ToolCallSettled {
                call_id: ToolCallId::new("c1"),
                result: ToolResult::success("ok"),
                outcome: astrcode_core::event::ToolCallOutcome::Completed,
            },
        ),
        turn_event(
            5,
            &session_id,
            &turn_id,
            DurableEventPayload::AssistantMessage {
                message_id: a2.clone(),
                text: "done".into(),
                reasoning_content: None,
                thinking_blocks: Vec::new(),
                outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
            },
        ),
    ];

    let model = replay(session_id.clone(), &events).unwrap();
    let ids: Vec<Option<&MessageId>> = model
        .model_context
        .messages
        .iter()
        .map(|m| m.message_id.as_ref())
        .collect();
    assert_eq!(ids, vec![Some(&u1), Some(&a1), None, Some(&a2)]);

    let fork_id = SessionId::new("session-msg-ids-fork");
    let forked = replay(
        fork_id.clone(),
        &[
            started(0, &fork_id),
            event(
                1,
                &fork_id,
                DurableEventPayload::SessionForked {
                    source_session_id: session_id,
                    source_cursor: "5".into(),
                    first_user_message: Some("hello".into()),
                    messages: model
                        .model_context
                        .messages
                        .iter()
                        .map(|m| TranscriptMessage {
                            message_id: m.message_id.clone(),
                            message: (*m.message).clone(),
                            origin: m.origin,
                        })
                        .collect(),
                    input_token_anchor: None,
                },
            ),
        ],
    )
    .unwrap();
    let forked_ids: Vec<Option<&MessageId>> = forked
        .model_context
        .messages
        .iter()
        .map(|m| m.message_id.as_ref())
        .collect();
    assert_eq!(forked_ids, vec![Some(&u1), Some(&a1), None, Some(&a2)]);
}

#[test]
fn legacy_v3_custom_event_replays_as_noop() {
    let session_id = SessionId::new("session-legacy-custom");
    let legacy_payload: DurableEventPayload = serde_json::from_value(serde_json::json!({
        "type": "custom_event",
        "extension_id": "astrcode.memory",
        "event_type": "memory.created",
        "schema_version": 1,
        "audience": "session",
        "causation_id": null,
        "cascade_depth": 0,
        "payload": { "id": "m-1" }
    }))
    .unwrap();
    let model = replay(
        session_id.clone(),
        &[
            started(0, &session_id),
            event(1, &session_id, legacy_payload),
        ],
    )
    .unwrap();
    assert_eq!(model.stats.last_seq, 1);
    assert!(model.model_context.messages.is_empty());
}
