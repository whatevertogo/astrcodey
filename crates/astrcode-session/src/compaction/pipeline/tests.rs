use std::sync::Arc;

use astrcode_core::{
    compaction::CompactStrategy,
    event::{DurableEventPayload, EventPayload, LiveEventPayload},
    hooks::{
        CompactContributions, CompactRetainedContext, PreCompactResult, RuntimePostCompactContext,
        RuntimePreCompactContext,
    },
    runtime_ports::{RuntimePortError, TurnHooks},
    types::{new_message_id, new_session_id},
};
use astrcode_storage::{SessionStore, in_memory::InMemoryEventStore};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use super::{CompactionPipeline, CompactionPipelineOutcome};
use crate::{
    Session, SessionCreateParams, SessionEventSink, SessionRuntimeState,
    test_support::{ChannelObserver, test_runtime_services_with_hooks},
    turn_context::hook_call_context_for_read_model,
};

#[derive(Clone, Copy)]
enum Scenario {
    Success,
    Blocked,
    SyncFailed,
}

struct RecordingHooks {
    scenario: Scenario,
    calls: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait::async_trait]
impl TurnHooks for RecordingHooks {
    async fn collect_pre_compact(
        &self,
        ctx: RuntimePreCompactContext,
    ) -> Result<PreCompactResult, RuntimePortError> {
        self.calls.lock().push("pre");
        assert_eq!(ctx.message_count(), 8);
        if matches!(self.scenario, Scenario::Blocked) {
            return Ok(PreCompactResult::Block {
                reason: "blocked by test hook".into(),
            });
        }
        Ok(PreCompactResult::Contributions(CompactContributions {
            instructions: vec!["preserve extension facts".into()],
            retained_context: vec![
                CompactRetainedContext::Note {
                    title: "First".into(),
                    body: "first contribution".into(),
                },
                CompactRetainedContext::File {
                    path: "src/lib.rs".into(),
                    content: "fresh file content".into(),
                },
                CompactRetainedContext::Note {
                    title: "Last".into(),
                    body: "last contribution".into(),
                },
            ],
        }))
    }

    async fn notify_post_compact(
        &self,
        ctx: RuntimePostCompactContext,
    ) -> Result<(), RuntimePortError> {
        assert!(ctx.message_count() > 0 && ctx.message_count() < 8);
        assert!(!ctx.summary().is_empty());
        self.calls.lock().push("post");
        Ok(())
    }
}

fn record_compaction_event(
    payload: &EventPayload,
    started: &mut usize,
    terminals: &mut Vec<&'static str>,
) {
    match payload {
        EventPayload::Live(LiveEventPayload::CompactionStarted) => *started += 1,
        EventPayload::Live(LiveEventPayload::CompactionEnded { outcome }) => {
            terminals.push(match outcome {
                astrcode_core::event::CompactionOutcome::Completed { .. } => "completed",
                astrcode_core::event::CompactionOutcome::Skipped { .. } => "skipped",
                astrcode_core::event::CompactionOutcome::Failed { .. } => "failed",
            })
        },
        _ => {},
    }
}

#[tokio::test]
async fn pipeline_orders_durability_hooks_and_exactly_one_terminal_for_each_outcome() {
    for scenario in [Scenario::Success, Scenario::Blocked, Scenario::SyncFailed] {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let observed_calls = Arc::clone(&calls);
        let store = Arc::new(
            InMemoryEventStore::new()
                .with_journal_observer(move |op| observed_calls.lock().push(op)),
        );
        let hooks: Arc<dyn TurnHooks> = Arc::new(RecordingHooks {
            scenario,
            calls: Arc::clone(&calls),
        });
        let services = test_runtime_services_with_hooks(Arc::clone(&hooks));
        let session_id = new_session_id();
        let store_port: Arc<dyn SessionStore> = store.clone();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let event_sink = Arc::new(SessionEventSink::new(ChannelObserver::new(event_tx)));
        let runtime = Arc::new(SessionRuntimeState::new_with_event_sink(
            session_id, store_port, event_sink,
        ));
        let working_dir = tempfile::tempdir().unwrap();
        let session = Session::create_with_params(SessionCreateParams {
            working_dir: working_dir.path().to_string_lossy().into_owned(),
            model_id: "mock-model".into(),
            model_override: None,
            parent_session_id: None,
            tool_selection: None,
            source_extension: None,
            extra_system_prompt: None,
            initial_system_prompt: None,
            runtime,
            runtime_services: services,
        })
        .await
        .unwrap();

        for index in 0..4 {
            session
                .emit_durable(
                    None,
                    DurableEventPayload::UserMessage {
                        message_id: new_message_id(),
                        text: format!("old user {index}"),
                        attachments: Vec::new(),
                        accepted_seq: None,
                    },
                )
                .await
                .unwrap();
            session
                .emit_durable(
                    None,
                    DurableEventPayload::AssistantMessage {
                        message_id: new_message_id(),
                        text: format!("old answer {index}"),
                        reasoning_content: None,
                        thinking_blocks: Vec::new(),
                        outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
                    },
                )
                .await
                .unwrap();
        }

        calls.lock().clear();
        while event_rx.try_recv().is_ok() {}
        match scenario {
            Scenario::SyncFailed => store.fail_next_sync(),
            Scenario::Success | Scenario::Blocked => {},
        }

        let model = session.read_model().await.unwrap();
        let hook_call = hook_call_context_for_read_model(
            session.id(),
            &model,
            session.session_store_dir().await.unwrap(),
        );
        let pre_hook_messages = crate::projection_context::context_snapshot(&model).into_messages();
        let (runtime_generation, _) = session
            .runtime_services()
            .pin_turn_generation()
            .await
            .unwrap();
        let outcome = CompactionPipeline {
            session: &session,
            llm: session.runtime_services().llm(),
            context_settings: &runtime_generation.effective().context,
            extension_runner: hooks.as_ref(),
            hook_call,
            pre_hook_messages,
            tools: Arc::from([]),
            deferred_catalog: Arc::from([]),
            strategy: CompactStrategy::Manual {
                keep_recent_turns: Some(1),
            },
            keep_recent_turns_override: None,
            use_llm: false,
            pre_tokens_hint: None,
        }
        .run()
        .await;

        let (expected_calls, expected_terminal) = match scenario {
            Scenario::Success => (vec!["pre", "append", "sync", "post"], "completed"),
            Scenario::Blocked => (vec!["pre"], "skipped"),
            Scenario::SyncFailed => (vec!["pre", "append", "sync"], "failed"),
        };
        assert_eq!(*calls.lock(), expected_calls);
        assert!(matches!(
            (scenario, &outcome),
            (
                Scenario::Success,
                CompactionPipelineOutcome::Compacted { .. }
            ) | (Scenario::Blocked, CompactionPipelineOutcome::Skipped { .. })
                | (
                    Scenario::SyncFailed,
                    CompactionPipelineOutcome::Failed { .. }
                )
        ));
        if matches!(scenario, Scenario::Success) {
            let model = session.read_model().await.unwrap();
            let retained_context = model
                .model_context
                .messages
                .iter()
                .map(|entry| entry.message.joined_display_text("\n"))
                .find(|text| text.contains("<post_compact_context>"))
                .expect("durable rewrite must include extension contributions");
            let first = retained_context.find("First").unwrap();
            let file = retained_context.find("src/lib.rs").unwrap();
            let last = retained_context.find("Last").unwrap();
            assert!(first < file && file < last);
        }

        let mut started = 0;
        let mut terminals = Vec::new();
        while terminals.is_empty() {
            let event = tokio::time::timeout(std::time::Duration::from_secs(1), event_rx.recv())
                .await
                .expect("compaction live event should be published")
                .expect("event observer should remain connected");
            record_compaction_event(&event.payload, &mut started, &mut terminals);
        }
        tokio::task::yield_now().await;
        while let Ok(event) = event_rx.try_recv() {
            record_compaction_event(&event.payload, &mut started, &mut terminals);
        }
        assert_eq!(started, 1);
        assert_eq!(terminals, vec![expected_terminal]);
    }
}

#[tokio::test]
async fn pipeline_aborts_promptly_when_cancellation_token_fires_during_llm_summary() {
    use astrcode_core::llm::{LlmError, LlmEvent, LlmProvider, LlmRequest, ModelLimits};
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    struct HangingCompactLlm {
        started: Notify,
        _hold: Mutex<Vec<mpsc::UnboundedSender<LlmEvent>>>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for HangingCompactLlm {
        async fn generate_request(
            &self,
            _request: LlmRequest,
        ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
            let (tx, rx) = mpsc::unbounded_channel();
            self._hold.lock().push(tx);
            self.started.notify_one();
            Ok(rx)
        }

        fn model_limits(&self) -> ModelLimits {
            ModelLimits::testing(1024)
        }
    }

    let store = Arc::new(InMemoryEventStore::new());
    let store_port: Arc<dyn SessionStore> = store;
    let services = crate::test_support::test_runtime_services();
    let runtime = Arc::new(SessionRuntimeState::new(new_session_id(), store_port));
    let working_dir = tempfile::tempdir().unwrap();
    let session = Session::create_with_params(SessionCreateParams {
        working_dir: working_dir.path().to_string_lossy().into_owned(),
        model_id: "mock-model".into(),
        model_override: None,
        parent_session_id: None,
        tool_selection: None,
        source_extension: None,
        extra_system_prompt: None,
        initial_system_prompt: None,
        runtime,
        runtime_services: services,
    })
    .await
    .unwrap();

    for index in 0..3 {
        session
            .emit_durable(
                None,
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: format!("user {index}"),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            )
            .await
            .unwrap();
        session
            .emit_durable(
                None,
                DurableEventPayload::AssistantMessage {
                    message_id: new_message_id(),
                    text: format!("assistant {index}"),
                    reasoning_content: None,
                    thinking_blocks: Vec::new(),
                    outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
                },
            )
            .await
            .unwrap();
    }

    let hanging_llm = Arc::new(HangingCompactLlm {
        started: Notify::new(),
        _hold: Mutex::new(Vec::new()),
    });
    let cancellation = CancellationToken::new();
    let model = session.read_model().await.unwrap();
    let hook_call = hook_call_context_for_read_model(
        session.id(),
        &model,
        session.session_store_dir().await.unwrap(),
    )
    .with_cancellation(cancellation.clone());
    let pre_hook_messages = crate::projection_context::context_snapshot(&model).into_messages();
    let (runtime_generation, _) = session
        .runtime_services()
        .pin_turn_generation()
        .await
        .unwrap();
    let hooks = astrcode_core::runtime_ports::NoopRuntimePorts;

    let started_llm = Arc::clone(&hanging_llm);
    let cancel_trigger = cancellation.clone();
    let canceller = tokio::spawn(async move {
        started_llm.started.notified().await;
        cancel_trigger.cancel();
    });

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        CompactionPipeline {
            session: &session,
            llm: hanging_llm,
            context_settings: &runtime_generation.effective().context,
            extension_runner: &hooks,
            hook_call,
            pre_hook_messages,
            tools: Arc::from([]),
            deferred_catalog: Arc::from([]),
            strategy: CompactStrategy::Manual {
                keep_recent_turns: Some(1),
            },
            keep_recent_turns_override: None,
            use_llm: true,
            pre_tokens_hint: None,
        }
        .run(),
    )
    .await
    .expect("compaction pipeline must abort promptly on cancellation");
    canceller.await.unwrap();

    assert!(
        matches!(
            &outcome,
            CompactionPipelineOutcome::Skipped { message } if message.contains("cancelled")
        ),
        "expected cancelled skip outcome, got {outcome:?}"
    );
    assert!(
        session
            .read_model()
            .await
            .unwrap()
            .model_context
            .compactions
            .is_empty(),
        "cancelled compaction must not persist a TranscriptRewritten event"
    );
}

#[tokio::test]
async fn request_compact_summary_forwards_tools_and_native_deferred_then_drops_on_ptl_fallback() {
    use astrcode_context::compaction::CompactLlmRequest;
    use astrcode_core::{
        llm::{
            LlmCachePolicy, LlmContent, LlmError, LlmEvent, LlmMessage, LlmProvider, LlmRequest,
            LlmRole, ModelLimits,
        },
        tool::{ToolDefinition, ToolOrigin},
    };
    use parking_lot::Mutex;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::request_compact_summary;

    struct CapturingCompactLlm(Mutex<Vec<LlmRequest>>);

    #[async_trait::async_trait]
    impl LlmProvider for CapturingCompactLlm {
        async fn generate_request(
            &self,
            request: LlmRequest,
        ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
            self.0.lock().push(request);
            let (tx, rx) = mpsc::unbounded_channel();
            let _ = tx.send(LlmEvent::ContentDelta { delta: "ok".into() });
            let _ = tx.send(LlmEvent::Done {
                finish_reason: "stop".into(),
            });
            Ok(rx)
        }

        fn supports_native_deferred_tools(&self) -> bool {
            true
        }

        fn model_limits(&self) -> ModelLimits {
            ModelLimits::testing(8192)
        }
    }

    let tool = |name: &str| ToolDefinition {
        name: name.into(),
        description: name.into(),
        parameters: serde_json::json!({"type": "object"}),
        strict: false,
        origin: ToolOrigin::Bundled,
    };
    let llm = Arc::new(CapturingCompactLlm(Mutex::new(Vec::new())));
    let visible = vec![tool("read"), tool("mcp__a")];
    let deferred_catalog = vec![tool("mcp__a"), tool("mcp__b")];
    let messages = vec![
        LlmMessage::user("hi"),
        LlmMessage {
            role: LlmRole::Tool,
            content: vec![
                LlmContent::ToolResult {
                    tool_call_id: "c1".into(),
                    content: "loaded".into(),
                    is_error: false,
                },
                LlmContent::ToolReference {
                    tool_name: "mcp__a".into(),
                },
            ],
            name: None,
            reasoning_content: None,
        },
        LlmMessage::user("compact prompt"),
    ];

    let visible: Arc<[ToolDefinition]> = visible.into();
    let deferred_catalog: Arc<[ToolDefinition]> = deferred_catalog.into();
    request_compact_summary(
        None,
        llm.clone(),
        CompactLlmRequest {
            messages: messages.clone(),
            durable_prefix_len: Some(2),
        },
        Arc::clone(&visible),
        Arc::clone(&deferred_catalog),
        512,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    request_compact_summary(
        None,
        llm.clone(),
        CompactLlmRequest {
            messages,
            durable_prefix_len: None,
        },
        visible,
        deferred_catalog,
        512,
        CancellationToken::new(),
    )
    .await
    .unwrap();

    let captured = llm.0.lock();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0].tools.len(), 1);
    assert_eq!(captured[0].tools[0].name, "read");
    assert_eq!(captured[0].deferred_tools.len(), 2);
    assert_eq!(
        captured[0].cache_policy,
        LlmCachePolicy::ConversationPrefix {
            durable_prefix_len: 2,
        }
    );
    assert!(captured[1].tools.is_empty());
    assert!(captured[1].deferred_tools.is_empty());
    assert_eq!(captured[1].cache_policy, LlmCachePolicy::FullConversation);
}

#[tokio::test]
async fn reactive_micro_compact_watermark_does_not_corrupt_subsequent_compaction_persistence() {
    struct EmptyHooks;

    #[async_trait::async_trait]
    impl TurnHooks for EmptyHooks {}

    let store = Arc::new(InMemoryEventStore::new());
    let hooks: Arc<dyn TurnHooks> = Arc::new(EmptyHooks);
    let services = test_runtime_services_with_hooks(Arc::clone(&hooks));
    let session_id = new_session_id();
    let store_port: Arc<dyn SessionStore> = store.clone();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let event_sink = Arc::new(SessionEventSink::new(ChannelObserver::new(event_tx)));
    let runtime = Arc::new(SessionRuntimeState::new_with_event_sink(
        session_id, store_port, event_sink,
    ));
    let working_dir = tempfile::tempdir().unwrap();
    let session = Session::create_with_params(SessionCreateParams {
        working_dir: working_dir.path().to_string_lossy().into_owned(),
        model_id: "mock-model".into(),
        model_override: None,
        parent_session_id: None,
        tool_selection: None,
        source_extension: None,
        extra_system_prompt: None,
        initial_system_prompt: None,
        runtime,
        runtime_services: services,
    })
    .await
    .unwrap();

    for index in 0..3 {
        let call_id = format!("call-{index}");
        session
            .emit_durable(
                None,
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: format!("user turn {index}"),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            )
            .await
            .unwrap();
        session
            .emit_durable(
                None,
                DurableEventPayload::ToolCallRequested {
                    call_id: call_id.clone().into(),
                    provider_call_id: call_id.clone(),
                    tool_name: "read".into(),
                    arguments: serde_json::json!({ "path": "big.txt" }).to_string(),
                },
            )
            .await
            .unwrap();
        session
            .emit_durable(
                None,
                DurableEventPayload::ToolCallSettled {
                    call_id: call_id.into(),
                    outcome: astrcode_core::event::ToolCallOutcome::Completed,
                    result: astrcode_core::tool::ToolResult::success("x".repeat(4096)),
                },
            )
            .await
            .unwrap();
        session
            .emit_durable(
                None,
                DurableEventPayload::AssistantMessage {
                    message_id: new_message_id(),
                    text: format!("assistant turn {index}"),
                    reasoning_content: None,
                    thinking_blocks: Vec::new(),
                    outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
                },
            )
            .await
            .unwrap();
    }

    // Simulate reactive micro-compact advancing the sticky watermark to the end of the transcript,
    // including the oversized tool result inside the most recent retained turn.
    let model = session.read_model().await.unwrap();
    let total_messages = model.model_context.messages.len();
    session
        .runtime()
        .advance_micro_compact_watermark(total_messages);

    let hook_call = hook_call_context_for_read_model(
        session.id(),
        &model,
        session.session_store_dir().await.unwrap(),
    );
    let pre_hook_messages = crate::projection_context::context_snapshot(&model).into_messages();
    let (runtime_generation, _) = session
        .runtime_services()
        .pin_turn_generation()
        .await
        .unwrap();
    let outcome = CompactionPipeline {
        session: &session,
        llm: session.runtime_services().llm(),
        extension_runner: hooks.as_ref(),
        context_settings: &runtime_generation.effective().context,
        hook_call,
        pre_hook_messages,
        tools: Arc::from([]),
        deferred_catalog: Arc::from([]),
        strategy: CompactStrategy::Manual {
            keep_recent_turns: Some(1),
        },
        keep_recent_turns_override: None,
        use_llm: false,
        pre_tokens_hint: None,
    }
    .run()
    .await;

    assert!(
        matches!(outcome, CompactionPipelineOutcome::Compacted { .. }),
        "compaction with keep_recent_turns=1 must succeed after reactive micro-compact, got \
         {outcome:?}"
    );
}
