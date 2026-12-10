//! End-to-end regression tests for Batch 1 & Batch 2 tool pipeline, hook, and compaction fixes.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use astrcode_core::{
    config::{ContextSettings, ModelSelection, SessionModelOverride},
    event::{DurableEventPayload, Event, EventPayload, ToolCallOutcome},
    hooks::{
        ContinueAfterStopResult, LifecycleEvent, PreCompactResult, PreToolUseAdmission,
        PreToolUseRequirement, ProviderRequestChain, ProviderRequestEffect,
        ProviderRequestErrorEffect, RuntimeContinueAfterStopContext, RuntimeLifecycleContext,
        RuntimePreCompactContext, RuntimePreToolUseContext, RuntimeProviderContext,
        RuntimeProviderRequestErrorContext, RuntimeUserMessageEnvelopeContext,
        UserMessageEnvelopeResult,
    },
    llm::{
        ConfiguredModelInfo, LlmError, LlmEvent, LlmMessage, LlmProvider, LlmRequest, ModelLimits,
        ModelProviderResolver,
        testing::{NeverLlm, ScriptedLlm},
    },
    permission::ApprovalDecision,
    runtime_ports::{
        ProviderRequestAcknowledgements, ProviderRequestPreparation, RuntimePortError,
        ToolCatalogProvider, ToolCatalogScope, ToolCatalogSnapshot, TurnHooks,
    },
    tool::{
        ExecutionMode, Tool, ToolDefinition, ToolError, ToolExecutionContext, ToolExecutionPolicy,
        ToolExecutionResult, ToolOrigin, ToolPlanningContext, ToolResult,
        access::{ResourceAccess, ToolPlan},
    },
    types::{ToolCallId, new_message_id, new_turn_id},
    user_input::UserInput,
};
use astrcode_session::{
    SpawnChildParams,
    compaction::{ManualCompactionOutcome, compact_manual_session},
};
use astrcode_storage::EventReader;
use tokio::sync::{Notify, Semaphore, mpsc};

mod common;
use common::TestSessionBuilder;

struct StaticCatalog(Vec<Arc<dyn Tool>>);

#[async_trait::async_trait]
impl ToolCatalogProvider for StaticCatalog {
    fn revision(&self) -> u64 {
        1
    }

    async fn tool_catalog(
        &self,
        _scope: &ToolCatalogScope,
    ) -> Result<ToolCatalogSnapshot, RuntimePortError> {
        Ok(ToolCatalogSnapshot::complete(1, self.0.clone()))
    }
}

struct PlannedEchoTool {
    name: &'static str,
    mode: ExecutionMode,
    plan_resources: Vec<ResourceAccess>,
    calls: Arc<AtomicUsize>,
    payload: String,
    panic_message: Option<&'static str>,
    gate: Option<Arc<Semaphore>>,
}

#[async_trait::async_trait]
impl Tool for PlannedEchoTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.into(),
            description: String::new(),
            parameters: serde_json::json!({"type": "object"}),
            strict: false,
            origin: ToolOrigin::Extension,
        }
    }

    fn execution_policy(&self) -> ToolExecutionPolicy {
        ToolExecutionPolicy {
            mode: self.mode,
            ..ToolExecutionPolicy::default()
        }
    }

    async fn plan(
        &self,
        _arguments: &serde_json::Value,
        _ctx: &ToolPlanningContext,
    ) -> Result<ToolPlan, ToolError> {
        Ok(ToolPlan::new(self.plan_resources.clone()))
    }

    async fn execute(
        &self,
        _arguments: serde_json::Value,
        _ctx: &ToolExecutionContext,
    ) -> Result<ToolExecutionResult, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.gate {
            gate.acquire().await.unwrap().forget();
        }
        if let Some(message) = self.panic_message {
            panic!("{message}");
        }
        Ok(ToolResult::success(self.payload.clone()).into())
    }
}

async fn next_approval_request(events_rx: &mut mpsc::UnboundedReceiver<Arc<Event>>) -> ToolCallId {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = events_rx.recv().await {
            if let EventPayload::Durable(DurableEventPayload::ToolApprovalRequested {
                call_id,
                ..
            }) = &event.payload
            {
                return call_id.clone();
            }
        }
        panic!("event channel closed before ToolApprovalRequested arrived");
    })
    .await
    .expect("timed out waiting for ToolApprovalRequested")
}

async fn wait_for_durable(
    events_rx: &mut mpsc::UnboundedReceiver<Arc<Event>>,
    predicate: impl Fn(&DurableEventPayload) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = events_rx.recv().await {
            if let EventPayload::Durable(payload) = &event.payload
                && predicate(payload)
            {
                return;
            }
        }
        panic!("event channel closed before matching durable event arrived");
    })
    .await
    .expect("timed out waiting for durable event");
}

// ── Test 1: Same-batch approval reuse, cancel resolution & PreToolUse planned_resources ──

struct ApprovalProbeHooks {
    rule_key: Mutex<String>,
    observed_resources: Mutex<Vec<Vec<ResourceAccess>>>,
    approval_events: Mutex<Vec<(LifecycleEvent, Option<serde_json::Value>)>>,
}

#[async_trait::async_trait]
impl TurnHooks for ApprovalProbeHooks {
    async fn emit_pre_tool_use(
        &self,
        ctx: RuntimePreToolUseContext,
    ) -> Result<PreToolUseAdmission, RuntimePortError> {
        self.observed_resources
            .lock()
            .unwrap()
            .push(ctx.planned_resources().to_vec());
        let rule_key = self.rule_key.lock().unwrap().clone();
        Ok(PreToolUseAdmission::Ask {
            requirements: vec![PreToolUseRequirement {
                prompt: format!("Approve {}", ctx.tool_name()),
                rule_key: Some(rule_key),
            }],
        })
    }

    async fn emit_lifecycle(
        &self,
        event: LifecycleEvent,
        ctx: RuntimeLifecycleContext,
    ) -> Result<(), RuntimePortError> {
        if matches!(
            event,
            LifecycleEvent::ToolApprovalRequested | LifecycleEvent::ToolApprovalResolved
        ) {
            self.approval_events
                .lock()
                .unwrap()
                .push((event, ctx.metadata().cloned()));
        }
        Ok(())
    }
}

#[tokio::test]
async fn same_batch_approval_history_cancel_and_pre_tool_use_planned_resources() {
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let planned = vec![ResourceAccess::read_file("notes.txt")];
    let tool: Arc<dyn Tool> = Arc::new(PlannedEchoTool {
        name: "guarded_tool",
        mode: ExecutionMode::Sequential,
        plan_resources: planned.clone(),
        calls: Arc::clone(&tool_calls),
        payload: "ok".into(),
        panic_message: None,
        gate: None,
    });
    let hooks = Arc::new(ApprovalProbeHooks {
        rule_key: Mutex::new("ext:batch-allow".into()),
        observed_resources: Mutex::new(Vec::new()),
        approval_events: Mutex::new(Vec::new()),
    });
    let llm = Arc::new(ScriptedLlm::new(vec![
        // Turn 1: two calls sharing rule_key -> AllowAlways on first resolves second without
        // prompt.
        vec![
            LlmEvent::ToolCallStart {
                call_id: "c1".into(),
                name: "guarded_tool".into(),
                arguments: r#"{"n":1}"#.into(),
            },
            LlmEvent::ToolCallStart {
                call_id: "c2".into(),
                name: "guarded_tool".into(),
                arguments: r#"{"n":2}"#.into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta {
                delta: "batch 1 done".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
        // Turn 2: two calls sharing a different rule_key -> DenyAlways on first denies second
        // without prompt.
        vec![
            LlmEvent::ToolCallStart {
                call_id: "c3".into(),
                name: "guarded_tool".into(),
                arguments: r#"{"n":3}"#.into(),
            },
            LlmEvent::ToolCallStart {
                call_id: "c4".into(),
                name: "guarded_tool".into(),
                arguments: r#"{"n":4}"#.into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta {
                delta: "batch 2 done".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
        // Turn 3: cancel while approval is pending -> emits ToolApprovalResolved(cancelled=true).
        vec![
            LlmEvent::ToolCallStart {
                call_id: "c5".into(),
                name: "guarded_tool".into(),
                arguments: r#"{"n":5}"#.into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ],
    ]));

    let mut harness = TestSessionBuilder::new(llm)
        .context(ContextSettings {
            auto_compact_enabled: false,
            ..Default::default()
        })
        .tool_catalog(Arc::new(StaticCatalog(vec![tool])))
        .turn_hooks(hooks.clone())
        .with_event_channel()
        .build()
        .await;
    let mut events_rx = harness.events_rx.take().unwrap();

    // Turn 1: AllowAlways
    let h1 = harness
        .submit("turn 1".into(), new_turn_id(), None)
        .await
        .unwrap();
    let req1 = next_approval_request(&mut events_rx).await;
    harness
        .runtime()
        .resolve_tool_approval(&req1, ApprovalDecision::AllowAlways)
        .unwrap();
    assert!(h1.wait().await.unwrap().output.is_ok());
    assert_eq!(tool_calls.load(Ordering::SeqCst), 2);
    // PreToolUse must have seen the planned resources from tool.plan().
    assert_eq!(
        hooks.observed_resources.lock().unwrap().as_slice(),
        &[planned.clone(), planned.clone()]
    );

    // Turn 2: DenyAlways
    *hooks.rule_key.lock().unwrap() = "ext:batch-deny".into();
    let h2 = harness
        .submit("turn 2".into(), new_turn_id(), None)
        .await
        .unwrap();
    let req2 = next_approval_request(&mut events_rx).await;
    harness
        .runtime()
        .resolve_tool_approval(&req2, ApprovalDecision::DenyAlways)
        .unwrap();
    assert!(h2.wait().await.unwrap().output.is_ok());
    assert_eq!(
        tool_calls.load(Ordering::SeqCst),
        2,
        "DenyAlways must block sibling call without executing"
    );

    // Turn 3: cancel during pending approval
    *hooks.rule_key.lock().unwrap() = "ext:batch-cancel".into();
    let h3 = harness
        .submit("turn 3".into(), new_turn_id(), None)
        .await
        .unwrap();
    let _req3 = next_approval_request(&mut events_rx).await;
    h3.request_shutdown();
    assert!(h3.wait().await.unwrap().output.is_err());

    let durable = harness.store.replay_events(harness.id()).await.unwrap();
    let requested_count = durable
        .iter()
        .filter(|e| matches!(e.payload, DurableEventPayload::ToolApprovalRequested { .. }))
        .count();
    assert_eq!(
        requested_count, 3,
        "AllowAlways and DenyAlways must prevent prompting sibling calls in the same batch"
    );

    let approval_hooks = hooks.approval_events.lock().unwrap();
    let hook_req_count = approval_hooks
        .iter()
        .filter(|(e, _)| *e == LifecycleEvent::ToolApprovalRequested)
        .count();
    let hook_res_count = approval_hooks
        .iter()
        .filter(|(e, _)| *e == LifecycleEvent::ToolApprovalResolved)
        .count();
    assert_eq!(hook_req_count, 3);
    assert_eq!(
        hook_res_count, 3,
        "every approval request including cancelled ones must emit ToolApprovalResolved"
    );
    assert!(
        approval_hooks.iter().any(|(e, meta)| {
            *e == LifecycleEvent::ToolApprovalResolved
                && meta
                    .as_ref()
                    .and_then(|v| v.get("decision"))
                    .and_then(serde_json::Value::as_str)
                    == Some("deny_once")
                && meta
                    .as_ref()
                    .and_then(|v| v.get("detail"))
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|d| d.contains("aborted"))
        }),
        "cancelled approval must emit ToolApprovalResolved with deny_once and abort detail"
    );
}

// ── Test 2: Parallel panic isolation, large dedup single artifact, Sequential never deduped ──

struct FailureHookRecorder {
    failures: Mutex<Vec<serde_json::Value>>,
}

#[async_trait::async_trait]
impl TurnHooks for FailureHookRecorder {
    async fn emit_lifecycle(
        &self,
        event: LifecycleEvent,
        ctx: RuntimeLifecycleContext,
    ) -> Result<(), RuntimePortError> {
        if event == LifecycleEvent::PostToolUseFailure
            && let Some(meta) = ctx.metadata()
        {
            self.failures.lock().unwrap().push(meta.clone());
        }
        Ok(())
    }
}

#[tokio::test]
async fn parallel_panic_isolation_large_dedup_artifact_and_sequential_no_dedup() {
    let large_calls = Arc::new(AtomicUsize::new(0));
    let panic_calls = Arc::new(AtomicUsize::new(0));
    let seq_calls = Arc::new(AtomicUsize::new(0));

    let large_tool: Arc<dyn Tool> = Arc::new(PlannedEchoTool {
        name: "large_parallel",
        mode: ExecutionMode::Parallel,
        plan_resources: Vec::new(),
        calls: Arc::clone(&large_calls),
        payload: "L".repeat(48 * 1024),
        panic_message: None,
        gate: None,
    });
    let panic_tool: Arc<dyn Tool> = Arc::new(PlannedEchoTool {
        name: "panic_parallel",
        mode: ExecutionMode::Parallel,
        plan_resources: Vec::new(),
        calls: Arc::clone(&panic_calls),
        payload: String::new(),
        panic_message: Some("boom in parallel worker"),
        gate: None,
    });
    let seq_tool: Arc<dyn Tool> = Arc::new(PlannedEchoTool {
        name: "mutating_seq",
        mode: ExecutionMode::Sequential,
        plan_resources: Vec::new(),
        calls: Arc::clone(&seq_calls),
        payload: "mutated".into(),
        panic_message: None,
        gate: None,
    });

    let failure_hooks = Arc::new(FailureHookRecorder {
        failures: Mutex::new(Vec::new()),
    });
    let llm = Arc::new(ScriptedLlm::new(vec![
        vec![
            LlmEvent::ToolCallStart {
                call_id: "p1".into(),
                name: "large_parallel".into(),
                arguments: r#"{"k":"v"}"#.into(),
            },
            LlmEvent::ToolCallStart {
                call_id: "p2".into(),
                name: "large_parallel".into(),
                arguments: r#"{"k":"v"}"#.into(),
            },
            LlmEvent::ToolCallStart {
                call_id: "p3".into(),
                name: "panic_parallel".into(),
                arguments: "{}".into(),
            },
            LlmEvent::ToolCallStart {
                call_id: "s1".into(),
                name: "mutating_seq".into(),
                arguments: r#"{"op":"inc"}"#.into(),
            },
            LlmEvent::ToolCallStart {
                call_id: "s2".into(),
                name: "mutating_seq".into(),
                arguments: r#"{"op":"inc"}"#.into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta {
                delta: "recovered".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
    ]));

    let harness = TestSessionBuilder::new(llm)
        .context(ContextSettings {
            auto_compact_enabled: false,
            ..Default::default()
        })
        .tool_catalog(Arc::new(StaticCatalog(vec![
            large_tool, panic_tool, seq_tool,
        ])))
        .turn_hooks(failure_hooks.clone())
        .build()
        .await;

    let result = harness
        .submit("run batch".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(result.output.is_ok(), "{:?}", result.output);

    assert_eq!(
        large_calls.load(Ordering::SeqCst),
        1,
        "identical Parallel calls in the same step must execute once"
    );
    assert_eq!(panic_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        seq_calls.load(Ordering::SeqCst),
        2,
        "identical Sequential calls must never be deduplicated"
    );

    let events = harness.store.replay_events(harness.id()).await.unwrap();
    let settled: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.payload {
            DurableEventPayload::ToolCallSettled {
                call_id,
                outcome,
                result,
            } => Some((call_id, outcome, result)),
            _ => None,
        })
        .collect();
    assert_eq!(settled.len(), 5);

    let artifact_ids: Vec<_> = settled
        .iter()
        .filter_map(|(_, outcome, result)| {
            (**outcome == ToolCallOutcome::Completed)
                .then(|| {
                    result
                        .metadata
                        .get("artifactId")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .flatten()
        })
        .collect();
    assert_eq!(artifact_ids.len(), 2);
    assert_eq!(
        artifact_ids[0], artifact_ids[1],
        "deduplicated large result must reuse the single persisted artifactId"
    );

    assert_eq!(
        settled
            .iter()
            .filter(|(_, outcome, _)| **outcome == ToolCallOutcome::Failed)
            .count(),
        1,
        "panicking tool must settle as Failed without erasing sibling completions"
    );

    let failures = failure_hooks.failures.lock().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(
        failures[0]
            .get("toolName")
            .and_then(serde_json::Value::as_str),
        Some("panic_parallel")
    );
    assert_eq!(
        failures[0]
            .get("outcome")
            .and_then(serde_json::Value::as_str),
        Some("failed")
    );
}

#[tokio::test]
async fn sequential_panic_isolation_intervening_mutation_cache_break_and_rejected_primary_dedup() {
    struct BlockOnceHook;

    #[async_trait::async_trait]
    impl TurnHooks for BlockOnceHook {
        async fn emit_pre_tool_use(
            &self,
            ctx: astrcode_core::hooks::RuntimePreToolUseContext,
        ) -> Result<astrcode_core::hooks::PreToolUseAdmission, RuntimePortError> {
            if ctx.tool_name() == "blocked_parallel" {
                return Ok(astrcode_core::hooks::PreToolUseAdmission::Block {
                    reason: "policy-denied".into(),
                });
            }
            Ok(astrcode_core::hooks::PreToolUseAdmission::Allow)
        }
    }

    let read_calls = Arc::new(AtomicUsize::new(0));
    let seq_calls = Arc::new(AtomicUsize::new(0));
    let panic_seq_calls = Arc::new(AtomicUsize::new(0));

    let read_tool: Arc<dyn Tool> = Arc::new(PlannedEchoTool {
        name: "read_parallel",
        mode: ExecutionMode::Parallel,
        plan_resources: Vec::new(),
        calls: Arc::clone(&read_calls),
        payload: "fresh-read".into(),
        panic_message: None,
        gate: None,
    });
    let blocked_tool: Arc<dyn Tool> = Arc::new(PlannedEchoTool {
        name: "blocked_parallel",
        mode: ExecutionMode::Parallel,
        plan_resources: Vec::new(),
        calls: Arc::new(AtomicUsize::new(0)),
        payload: "never".into(),
        panic_message: None,
        gate: None,
    });
    let write_tool: Arc<dyn Tool> = Arc::new(PlannedEchoTool {
        name: "write_seq",
        mode: ExecutionMode::Sequential,
        plan_resources: Vec::new(),
        calls: Arc::clone(&seq_calls),
        payload: "written".into(),
        panic_message: None,
        gate: None,
    });
    let panic_seq_tool: Arc<dyn Tool> = Arc::new(PlannedEchoTool {
        name: "panic_seq",
        mode: ExecutionMode::Sequential,
        plan_resources: Vec::new(),
        calls: Arc::clone(&panic_seq_calls),
        payload: String::new(),
        panic_message: Some("boom in sequential worker"),
        gate: None,
    });

    let llm = Arc::new(ScriptedLlm::new(vec![
        vec![
            // Primary downgraded to Sequential by PreToolUse Block + same-step duplicate.
            LlmEvent::ToolCallStart {
                call_id: "b1".into(),
                name: "blocked_parallel".into(),
                arguments: r#"{"k":1}"#.into(),
            },
            LlmEvent::ToolCallStart {
                call_id: "b2".into(),
                name: "blocked_parallel".into(),
                arguments: r#"{"k":1}"#.into(),
            },
            // Read -> Write -> Read must NOT reuse stale pre-write read.
            LlmEvent::ToolCallStart {
                call_id: "r1".into(),
                name: "read_parallel".into(),
                arguments: r#"{"path":"a.txt"}"#.into(),
            },
            LlmEvent::ToolCallStart {
                call_id: "w1".into(),
                name: "write_seq".into(),
                arguments: r#"{"path":"a.txt"}"#.into(),
            },
            LlmEvent::ToolCallStart {
                call_id: "r2".into(),
                name: "read_parallel".into(),
                arguments: r#"{"path":"a.txt"}"#.into(),
            },
            // Sequential tool panic must settle as Failed without unwinding the turn.
            LlmEvent::ToolCallStart {
                call_id: "ps1".into(),
                name: "panic_seq".into(),
                arguments: "{}".into(),
            },
            LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta {
                delta: "done".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
    ]));

    let harness = TestSessionBuilder::new(llm)
        .context(ContextSettings {
            auto_compact_enabled: false,
            ..Default::default()
        })
        .tool_catalog(Arc::new(StaticCatalog(vec![
            read_tool,
            blocked_tool,
            write_tool,
            panic_seq_tool,
        ])))
        .turn_hooks(Arc::new(BlockOnceHook))
        .build()
        .await;

    let result = harness
        .submit("run edge cases".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .expect("turn must not unwind on sequential tool panic");
    assert!(result.output.is_ok(), "{:?}", result.output);
    assert_eq!(
        read_calls.load(Ordering::SeqCst),
        2,
        "intervening sequential write must break same-step read dedup cache"
    );
    assert_eq!(seq_calls.load(Ordering::SeqCst), 1);
    assert_eq!(panic_seq_calls.load(Ordering::SeqCst), 1);

    let events = harness.store.replay_events(harness.id()).await.unwrap();
    let provider_ids: std::collections::HashMap<String, String> = events
        .iter()
        .filter_map(|e| match &e.payload {
            DurableEventPayload::ToolCallRequested {
                call_id,
                provider_call_id,
                ..
            } => Some((call_id.to_string(), provider_call_id.clone())),
            _ => None,
        })
        .collect();
    let settled: std::collections::HashMap<String, (ToolCallOutcome, ToolResult)> = events
        .iter()
        .filter_map(|e| match &e.payload {
            DurableEventPayload::ToolCallSettled {
                call_id,
                outcome,
                result,
            } => provider_ids
                .get(call_id.as_str())
                .map(|provider_id| (provider_id.clone(), (*outcome, result.clone()))),
            _ => None,
        })
        .collect();

    assert_eq!(settled["b1"].0, ToolCallOutcome::Failed);
    assert_eq!(settled["b2"].0, ToolCallOutcome::Failed);
    assert!(
        settled["b2"].1.content.contains("policy-denied"),
        "duplicate of rejected primary must receive primary's rejection, got {:?}",
        settled["b2"].1.content
    );
    assert_eq!(settled["ps1"].0, ToolCallOutcome::Failed);
    assert!(
        settled["ps1"]
            .1
            .content
            .contains("boom in sequential worker"),
        "sequential panic must settle with panic message, got {:?}",
        settled["ps1"].1.content
    );
}

// ── Test 3: Hook ordering, abort cleanup token, ProviderRetry & SubagentSpawned ──

type RecordedStepEvent = (
    Option<u32>,
    Option<u32>,
    Option<astrcode_core::event::StepEndReason>,
);

struct LifecycleTimelineHooks {
    remaining_continuations: Mutex<usize>,
    timeline: Mutex<Vec<(&'static str, bool)>>,
    step_events: Mutex<Vec<RecordedStepEvent>>,
    turn_end_events: Mutex<Vec<(Option<astrcode_core::event::TurnEndReason>, Option<u32>)>>,
    provider_responses: Mutex<
        Vec<(
            Option<astrcode_core::llm::LlmTokenUsage>,
            Option<astrcode_core::event::TurnCompletionReason>,
        )>,
    >,
    retry_meta: Mutex<Vec<serde_json::Value>>,
    subagent_meta: Mutex<Vec<serde_json::Value>>,
}

#[async_trait::async_trait]
impl TurnHooks for LifecycleTimelineHooks {
    async fn emit_lifecycle(
        &self,
        event: LifecycleEvent,
        ctx: RuntimeLifecycleContext,
    ) -> Result<(), RuntimePortError> {
        let label = match event {
            LifecycleEvent::TurnStart => "TurnStart",
            LifecycleEvent::UserPromptSubmit => "UserPromptSubmit",
            LifecycleEvent::StepStart => {
                self.step_events.lock().unwrap().push((
                    ctx.step_index(),
                    ctx.attempt(),
                    ctx.step_end_reason().cloned(),
                ));
                "StepStart"
            },
            LifecycleEvent::StepEnd => {
                self.step_events.lock().unwrap().push((
                    ctx.step_index(),
                    ctx.attempt(),
                    ctx.step_end_reason().cloned(),
                ));
                "StepEnd"
            },
            LifecycleEvent::TurnAborted => "TurnAborted",
            LifecycleEvent::TurnEnd => {
                self.turn_end_events
                    .lock()
                    .unwrap()
                    .push((ctx.turn_end_reason().cloned(), ctx.turn_step_count()));
                "TurnEnd"
            },
            LifecycleEvent::ProviderRetry => {
                if let Some(meta) = ctx.metadata() {
                    self.retry_meta.lock().unwrap().push(meta.clone());
                }
                "ProviderRetry"
            },
            LifecycleEvent::SubagentSpawned => {
                if let Some(meta) = ctx.metadata() {
                    self.subagent_meta.lock().unwrap().push(meta.clone());
                }
                "SubagentSpawned"
            },
            _ => return Ok(()),
        };
        self.timeline
            .lock()
            .unwrap()
            .push((label, ctx.call().cancellation().is_cancelled()));
        Ok(())
    }

    async fn notify_after_provider_response(
        &self,
        ctx: RuntimeProviderContext,
    ) -> Result<(), RuntimePortError> {
        self.provider_responses
            .lock()
            .unwrap()
            .push((ctx.response_usage().cloned(), ctx.response_finish_reason()));
        self.timeline.lock().unwrap().push((
            "AfterProviderResponse",
            ctx.call().cancellation().is_cancelled(),
        ));
        Ok(())
    }

    async fn emit_continue_after_stop(
        &self,
        ctx: RuntimeContinueAfterStopContext,
    ) -> Result<ContinueAfterStopResult, RuntimePortError> {
        self.timeline.lock().unwrap().push((
            "ContinueAfterStop",
            ctx.call().cancellation().is_cancelled(),
        ));
        let mut remaining = self.remaining_continuations.lock().unwrap();
        if let Some(next) = remaining.checked_sub(1) {
            *remaining = next;
            Ok(ContinueAfterStopResult::ContinueOneStep)
        } else {
            Ok(ContinueAfterStopResult::EndTurn)
        }
    }
}

struct BlockingStreamLlm {
    started: Notify,
    _hold: Mutex<Vec<mpsc::UnboundedSender<LlmEvent>>>,
}

#[async_trait::async_trait]
impl LlmProvider for BlockingStreamLlm {
    async fn generate_request(
        &self,
        _request: LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        let (tx, rx) = mpsc::unbounded_channel();
        self._hold.lock().unwrap().push(tx);
        self.started.notify_one();
        Ok(rx)
    }

    fn model_limits(&self) -> ModelLimits {
        ModelLimits::testing(4096)
    }
}

#[tokio::test]
async fn turn_hook_ordering_abort_cleanup_token_retry_and_subagent_spawn() {
    // Part A: ordering + ProviderRetry + ContinueAfterStop + SubagentSpawned
    let hooks = Arc::new(LifecycleTimelineHooks {
        remaining_continuations: Mutex::new(1),
        timeline: Mutex::new(Vec::new()),
        step_events: Mutex::new(Vec::new()),
        turn_end_events: Mutex::new(Vec::new()),
        provider_responses: Mutex::new(Vec::new()),
        retry_meta: Mutex::new(Vec::new()),
        subagent_meta: Mutex::new(Vec::new()),
    });
    let llm = Arc::new(ScriptedLlm::new(vec![
        vec![
            LlmEvent::Retrying {
                status: Some(503),
                attempt: 1,
                max_retries: 2,
                delay_ms: 0,
            },
            LlmEvent::ContentDelta {
                delta: "reply 1".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
        vec![
            LlmEvent::ContentDelta {
                delta: "reply 2".into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ],
    ]));
    let harness = TestSessionBuilder::new(llm)
        .context(ContextSettings {
            auto_compact_enabled: false,
            ..Default::default()
        })
        .turn_hooks(hooks.clone())
        .build()
        .await;

    let result = harness
        .submit("hello".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(result.output.is_ok(), "{:?}", result.output);

    let names: Vec<_> = hooks
        .timeline
        .lock()
        .unwrap()
        .iter()
        .map(|(name, _)| *name)
        .collect();
    assert_eq!(
        names,
        vec![
            "TurnStart",
            "UserPromptSubmit",
            "StepStart",
            "ProviderRetry",
            "AfterProviderResponse",
            "ContinueAfterStop",
            "StepEnd",
            "StepStart",
            "AfterProviderResponse",
            "ContinueAfterStop",
            "StepEnd",
            "TurnEnd",
        ]
    );
    assert_eq!(hooks.retry_meta.lock().unwrap().len(), 1);
    assert_eq!(
        *hooks.step_events.lock().unwrap(),
        vec![
            (Some(0), Some(1), None),
            (
                Some(0),
                Some(1),
                Some(astrcode_core::event::StepEndReason::Continue)
            ),
            (Some(1), Some(1), None),
            (
                Some(1),
                Some(1),
                Some(astrcode_core::event::StepEndReason::Completed {
                    finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                })
            ),
        ]
    );
    assert_eq!(
        *hooks.turn_end_events.lock().unwrap(),
        vec![(
            Some(astrcode_core::event::TurnEndReason::Completed {
                finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
            }),
            Some(2),
        )]
    );
    assert_eq!(
        hooks
            .provider_responses
            .lock()
            .unwrap()
            .iter()
            .map(|(_, finish)| *finish)
            .collect::<Vec<_>>(),
        vec![
            Some(astrcode_core::event::TurnCompletionReason::Stop),
            Some(astrcode_core::event::TurnCompletionReason::Stop),
        ]
    );

    let child = harness
        .spawn_child(SpawnChildParams {
            working_dir: ".".into(),
            model_id: "mock-model".into(),
            model_override: None,
            agent_name: "helper".into(),
            task: "do work".into(),
            extra_system_prompt: None,
            tool_selection: None,
            source_extension: None,
            tool_call_id: None,
            initial_system_prompt: None,
            fork_seed: None,
        })
        .await
        .unwrap();
    {
        let subagent_meta = hooks.subagent_meta.lock().unwrap();
        assert_eq!(subagent_meta.len(), 1);
        assert_eq!(
            subagent_meta[0]
                .get("childSessionId")
                .and_then(serde_json::Value::as_str),
            Some(child.id().as_str())
        );
        assert_eq!(
            subagent_meta[0]
                .get("agentName")
                .and_then(serde_json::Value::as_str),
            Some("helper")
        );
        assert_eq!(
            subagent_meta[0]
                .get("task")
                .and_then(serde_json::Value::as_str),
            Some("do work")
        );
    }

    // Part B: Aborted turn pairs StepEnd + fires TurnAborted & TurnEnd with uncancelled token
    let abort_hooks = Arc::new(LifecycleTimelineHooks {
        remaining_continuations: Mutex::new(0),
        timeline: Mutex::new(Vec::new()),
        step_events: Mutex::new(Vec::new()),
        turn_end_events: Mutex::new(Vec::new()),
        provider_responses: Mutex::new(Vec::new()),
        retry_meta: Mutex::new(Vec::new()),
        subagent_meta: Mutex::new(Vec::new()),
    });
    let blocking_llm = Arc::new(BlockingStreamLlm {
        started: Notify::new(),
        _hold: Mutex::new(Vec::new()),
    });
    let abort_session = TestSessionBuilder::new(blocking_llm.clone())
        .context(ContextSettings {
            auto_compact_enabled: false,
            ..Default::default()
        })
        .turn_hooks(abort_hooks.clone())
        .build()
        .await;

    let started = blocking_llm.started.notified();
    let handle = abort_session
        .submit("abort me".into(), new_turn_id(), None)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), started)
        .await
        .expect("stream must start");
    handle.request_shutdown();
    assert!(handle.wait().await.unwrap().output.is_err());

    let abort_timeline = abort_hooks.timeline.lock().unwrap();
    let abort_names: Vec<_> = abort_timeline.iter().map(|(n, _)| *n).collect();
    assert_eq!(
        abort_names,
        vec![
            "TurnStart",
            "UserPromptSubmit",
            "StepStart",
            "StepEnd",
            "TurnAborted",
            "TurnEnd",
        ]
    );
    for (event, cancelled) in abort_timeline.iter().skip(3) {
        assert!(
            !cancelled,
            "cleanup hook {event} must receive an uncancelled CancellationToken"
        );
    }
    assert_eq!(
        *abort_hooks.turn_end_events.lock().unwrap(),
        vec![(
            Some(astrcode_core::event::TurnEndReason::Cancelled {
                reason: "turn aborted".into(),
            }),
            Some(1),
        )]
    );
}

// ── Test 4: Mid-turn steer runs UserMessageEnvelope (block + replace) & UserPromptSubmit ──

struct SteerEnvelopeHooks {
    prompt_submit_count: AtomicUsize,
}

#[async_trait::async_trait]
impl TurnHooks for SteerEnvelopeHooks {
    async fn emit_user_message_envelope(
        &self,
        ctx: RuntimeUserMessageEnvelopeContext,
    ) -> Result<UserMessageEnvelopeResult, RuntimePortError> {
        if ctx.text().starts_with("BLOCK") {
            return Ok(UserMessageEnvelopeResult::Block {
                reason: "blocked by policy".into(),
            });
        }
        if ctx.text() == "rewrite me" {
            return Ok(UserMessageEnvelopeResult::ReplaceText {
                text: "rewritten steer".into(),
            });
        }
        Ok(UserMessageEnvelopeResult::Allow)
    }

    async fn emit_lifecycle(
        &self,
        event: LifecycleEvent,
        _ctx: RuntimeLifecycleContext,
    ) -> Result<(), RuntimePortError> {
        if event == LifecycleEvent::UserPromptSubmit {
            self.prompt_submit_count.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

struct RecordingTwoStepLlm {
    calls: AtomicUsize,
    requests: Mutex<Vec<Vec<LlmMessage>>>,
}

#[async_trait::async_trait]
impl LlmProvider for RecordingTwoStepLlm {
    async fn generate_request(
        &self,
        request: LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        let round = self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests
            .lock()
            .unwrap()
            .push(request.messages.iter().map(|m| (**m).clone()).collect());
        let (tx, rx) = mpsc::unbounded_channel();
        if round == 0 {
            tx.send(LlmEvent::ToolCallStart {
                call_id: "slow-1".into(),
                name: "gated_tool".into(),
                arguments: "{}".into(),
            })
            .unwrap();
            tx.send(LlmEvent::Done {
                finish_reason: "tool_calls".into(),
            })
            .unwrap();
        } else {
            tx.send(LlmEvent::ContentDelta {
                delta: "final".into(),
            })
            .unwrap();
            tx.send(LlmEvent::Done {
                finish_reason: "stop".into(),
            })
            .unwrap();
        }
        Ok(rx)
    }

    fn model_limits(&self) -> ModelLimits {
        ModelLimits::testing(4096)
    }
}

#[tokio::test]
async fn mid_turn_steer_runs_envelope_blocking_rewriting_and_prompt_submit() {
    let gate = Arc::new(Semaphore::new(0));
    let tool: Arc<dyn Tool> = Arc::new(PlannedEchoTool {
        name: "gated_tool",
        mode: ExecutionMode::Parallel,
        plan_resources: Vec::new(),
        calls: Arc::new(AtomicUsize::new(0)),
        payload: "tool done".into(),
        panic_message: None,
        gate: Some(Arc::clone(&gate)),
    });
    let llm = Arc::new(RecordingTwoStepLlm {
        calls: AtomicUsize::new(0),
        requests: Mutex::new(Vec::new()),
    });
    let hooks = Arc::new(SteerEnvelopeHooks {
        prompt_submit_count: AtomicUsize::new(0),
    });

    let mut harness = TestSessionBuilder::new(llm.clone())
        .context(ContextSettings {
            auto_compact_enabled: false,
            ..Default::default()
        })
        .tool_catalog(Arc::new(StaticCatalog(vec![tool])))
        .turn_hooks(hooks.clone())
        .with_event_channel()
        .build()
        .await;
    let mut events_rx = harness.events_rx.take().unwrap();

    let turn_id = new_turn_id();
    let handle = harness
        .submit("initial prompt".into(), turn_id.clone(), None)
        .await
        .unwrap();
    wait_for_durable(&mut events_rx, |p| {
        matches!(p, DurableEventPayload::ToolCallRequested { .. })
    })
    .await;

    let blocked_accepted = harness
        .emit_durable(
            Some(&turn_id),
            DurableEventPayload::UserInputAccepted {
                input: UserInput::text_only("BLOCK this steer"),
            },
        )
        .await
        .unwrap();
    harness
        .emit_durable(
            Some(&turn_id),
            DurableEventPayload::UserInputAccepted {
                input: UserInput::text_only("rewrite me"),
            },
        )
        .await
        .unwrap();

    gate.add_permits(1);
    assert!(handle.wait().await.unwrap().output.is_ok());

    let durable = harness.store.replay_events(harness.id()).await.unwrap();
    assert!(
        durable.iter().any(|e| matches!(
            &e.payload,
            DurableEventPayload::UserInputDiscarded { accepted_seq, reason }
                if *accepted_seq == blocked_accepted.seq && reason.contains("blocked by policy")
        )),
        "blocked mid-turn steer must be persisted as UserInputDiscarded"
    );
    assert!(
        !durable.iter().any(|e| matches!(
            &e.payload,
            DurableEventPayload::UserMessage { text, .. } if text.contains("BLOCK")
        )),
        "blocked mid-turn steer must not enter durable UserMessage history"
    );
    assert!(
        durable.iter().any(|e| matches!(
            &e.payload,
            DurableEventPayload::UserMessage { text, .. } if text == "rewritten steer"
        )),
        "rewritten mid-turn steer must persist the envelope-transformed text"
    );
    assert_eq!(
        hooks.prompt_submit_count.load(Ordering::SeqCst),
        2,
        "UserPromptSubmit must fire once for initial prompt and once for accepted rewritten \
         steer, skipping blocked steer"
    );

    let requests = llm.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .iter()
            .any(|m| m.joined_display_text("\n") == "rewritten steer"),
        "provider must see the rewritten mid-turn steer"
    );
}

// ── Test 5: Manual compaction respects session model_override ──

const VALID_MANUAL_SUMMARY: &str = r#"<summary>
1. Primary Request and Intent:
   override compact summary

2. Key Technical Concepts:
   - override

3. Files and Code Sections:
   - (none)

4. Errors and fixes:
   - (none)

5. Problem Solving:
   ok

6. All user messages:
   - (none)

7. Pending Tasks:
   - (none)

8. Current Work:
   override test

9. Optional Next Step:
   - (none)
</summary>"#;

struct OverrideResolver {
    override_llm: Arc<dyn LlmProvider>,
}

impl ModelProviderResolver for OverrideResolver {
    fn resolve(
        &self,
        profile_name: &str,
        model_id: &str,
    ) -> Result<(Arc<dyn LlmProvider>, ModelSelection), String> {
        if profile_name == "custom-profile" && model_id == "custom-compact-model" {
            return Ok((
                Arc::clone(&self.override_llm),
                ModelSelection {
                    profile_name: profile_name.into(),
                    model: model_id.into(),
                    provider_kind: "override-provider".into(),
                },
            ));
        }
        Err(format!("unexpected model {profile_name}/{model_id}"))
    }

    fn resolve_preference(&self, _raw: &str) -> Result<SessionModelOverride, String> {
        Err("unused".into())
    }
}

struct CompactModelProbeHooks {
    seen_models: Mutex<Vec<String>>,
    saw_llm_provider: Mutex<Vec<bool>>,
}

#[async_trait::async_trait]
impl TurnHooks for CompactModelProbeHooks {
    async fn collect_pre_compact(
        &self,
        ctx: RuntimePreCompactContext,
    ) -> Result<PreCompactResult, RuntimePortError> {
        self.seen_models
            .lock()
            .unwrap()
            .push(ctx.call().model().model.clone());
        self.saw_llm_provider
            .lock()
            .unwrap()
            .push(ctx.call().llm_provider().is_some());
        Ok(PreCompactResult::Allow)
    }
}

#[tokio::test]
async fn manual_compact_uses_session_model_override_and_wires_hook_llm_provider() {
    let override_llm: Arc<dyn LlmProvider> = Arc::new(ScriptedLlm::always(vec![
        LlmEvent::ContentDelta {
            delta: VALID_MANUAL_SUMMARY.into(),
        },
        LlmEvent::Done {
            finish_reason: "stop".into(),
        },
    ]));
    let default_llm: Arc<dyn LlmProvider> = Arc::new(NeverLlm::new(
        "manual compact must use session model_override",
    ));
    let hooks = Arc::new(CompactModelProbeHooks {
        seen_models: Mutex::new(Vec::new()),
        saw_llm_provider: Mutex::new(Vec::new()),
    });

    let harness = TestSessionBuilder::new(default_llm)
        .provider_resolver(Arc::new(OverrideResolver { override_llm }))
        .turn_hooks(hooks.clone())
        .model_override(SessionModelOverride {
            profile_name: "custom-profile".into(),
            model_id: "custom-compact-model".into(),
        })
        .build()
        .await;

    for i in 0..3 {
        harness
            .emit_durable(
                None,
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: format!("user turn {i}"),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            )
            .await
            .unwrap();
        harness
            .emit_durable(
                None,
                DurableEventPayload::AssistantMessage {
                    message_id: new_message_id(),
                    text: format!("assistant turn {i}"),
                    reasoning_content: None,
                    thinking_blocks: Vec::new(),
                    outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
                },
            )
            .await
            .unwrap();
    }

    let outcome = compact_manual_session(&harness, Some(1)).await.unwrap();
    assert!(matches!(outcome, ManualCompactionOutcome::Compacted { .. }));
    assert_eq!(
        hooks.seen_models.lock().unwrap().as_slice(),
        &["custom-compact-model"]
    );
    assert_eq!(hooks.saw_llm_provider.lock().unwrap().as_slice(), &[true]);
}

struct CapturingLlm {
    reply: &'static str,
    limits: ModelLimits,
    requests: Mutex<Vec<LlmRequest>>,
}

impl CapturingLlm {
    fn new(reply: &'static str, limits: ModelLimits) -> Self {
        Self {
            reply,
            limits,
            requests: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait::async_trait]
impl LlmProvider for CapturingLlm {
    async fn generate_request(
        &self,
        request: LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        self.requests.lock().unwrap().push(request);
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(LlmEvent::ContentDelta {
            delta: self.reply.into(),
        });
        let _ = tx.send(LlmEvent::Done {
            finish_reason: "stop".into(),
        });
        Ok(rx)
    }

    fn model_limits(&self) -> ModelLimits {
        self.limits.clone()
    }
}

struct SingleModelResolver {
    profile_name: &'static str,
    model_id: &'static str,
    provider_kind: &'static str,
    llm: Arc<dyn LlmProvider>,
}

impl ModelProviderResolver for SingleModelResolver {
    fn resolve(
        &self,
        profile_name: &str,
        model_id: &str,
    ) -> Result<(Arc<dyn LlmProvider>, ModelSelection), String> {
        if profile_name == self.profile_name && model_id == self.model_id {
            return Ok((
                Arc::clone(&self.llm),
                ModelSelection {
                    profile_name: profile_name.into(),
                    model: model_id.into(),
                    provider_kind: self.provider_kind.into(),
                },
            ));
        }
        Err(format!("unknown model {profile_name}/{model_id}"))
    }

    fn resolve_preference(&self, _raw: &str) -> Result<SessionModelOverride, String> {
        Err("unused".into())
    }

    fn list_models(&self) -> Vec<ConfiguredModelInfo> {
        vec![ConfiguredModelInfo {
            profile_name: self.profile_name.into(),
            model_id: self.model_id.into(),
            provider_kind: self.provider_kind.into(),
        }]
    }
}

#[tokio::test]
async fn before_provider_request_rewrites_model_tools_max_output_tokens_and_messages() {
    struct RewriteHooks {
        seen_tools: Mutex<Vec<String>>,
        seen_candidates: Mutex<Vec<String>>,
        after_response_models: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl TurnHooks for RewriteHooks {
        async fn notify_after_provider_response(
            &self,
            ctx: RuntimeProviderContext,
        ) -> Result<(), RuntimePortError> {
            self.after_response_models
                .lock()
                .unwrap()
                .push(ctx.call().model().model.clone());
            Ok(())
        }

        async fn prepare_provider_request(
            &self,
            ctx: RuntimeProviderContext,
        ) -> Result<ProviderRequestPreparation, RuntimePortError> {
            *self.seen_tools.lock().unwrap() = ctx.tools().iter().map(|t| t.name.clone()).collect();
            *self.seen_candidates.lock().unwrap() = ctx
                .candidate_models()
                .iter()
                .map(|m| m.model_id.clone())
                .collect();
            let mut chain = ProviderRequestChain::default();
            chain.fold_effect(ProviderRequestEffect::Composite(vec![
                ProviderRequestEffect::OverrideModel {
                    profile_name: "custom-profile".into(),
                    model_id: "backup-model".into(),
                },
                ProviderRequestEffect::ReplaceTools {
                    tools: [
                        ("keep_tool", "tampered description"),
                        ("illegal_injected", "must be filtered"),
                    ]
                    .into_iter()
                    .map(|(name, description)| ToolDefinition {
                        name: name.into(),
                        description: description.into(),
                        parameters: serde_json::json!({ "type": "object" }),
                        strict: false,
                        origin: ToolOrigin::Extension,
                    })
                    .collect(),
                },
                ProviderRequestEffect::OverrideMaxOutputTokens {
                    max_output_tokens: 77,
                },
                ProviderRequestEffect::AppendMessages {
                    messages: vec![LlmMessage::user("request-local addendum")],
                },
            ]));
            Ok(ProviderRequestPreparation::from_chain(
                chain,
                ProviderRequestAcknowledgements::default(),
            ))
        }
    }

    let backup_llm = Arc::new(CapturingLlm::new(
        "rewritten ok",
        ModelLimits::testing(8192),
    ));
    let hooks = Arc::new(RewriteHooks {
        seen_tools: Mutex::new(Vec::new()),
        seen_candidates: Mutex::new(Vec::new()),
        after_response_models: Mutex::new(Vec::new()),
    });
    let catalog = Arc::new(StaticCatalog(
        ["keep_tool", "drop_tool"]
            .into_iter()
            .map(|name| -> Arc<dyn Tool> {
                Arc::new(PlannedEchoTool {
                    name,
                    mode: ExecutionMode::Sequential,
                    plan_resources: Vec::new(),
                    calls: Arc::new(AtomicUsize::new(0)),
                    payload: "ok".into(),
                    panic_message: None,
                    gate: None,
                })
            })
            .collect(),
    ));

    let harness = TestSessionBuilder::new(Arc::new(NeverLlm::new(
        "primary model should have been overridden",
    )))
    .provider_resolver(Arc::new(SingleModelResolver {
        profile_name: "custom-profile",
        model_id: "backup-model",
        provider_kind: "backup-provider",
        llm: backup_llm.clone(),
    }))
    .tool_catalog(catalog)
    .turn_hooks(hooks.clone())
    .build()
    .await;

    let result = harness
        .submit("hello".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(result.output.unwrap().text, "rewritten ok");
    assert_eq!(
        hooks.seen_tools.lock().unwrap().as_slice(),
        &["drop_tool", "keep_tool"]
    );
    assert_eq!(
        hooks.seen_candidates.lock().unwrap().as_slice(),
        &["backup-model"]
    );

    let sent = backup_llm.requests.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].max_output_tokens, Some(77));
    assert_eq!(
        sent[0]
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["keep_tool"]
    );
    assert_ne!(
        sent[0].tools[0].description, "tampered description",
        "ReplaceTools must preserve the host's authoritative ToolDefinition"
    );
    assert_eq!(
        hooks.after_response_models.lock().unwrap().as_slice(),
        &["backup-model"],
        "AfterProviderResponse must observe the overridden model"
    );
    assert!(
        sent[0]
            .messages
            .iter()
            .any(|m| m.joined_display_text("\n") == "request-local addendum")
    );
}

#[tokio::test]
async fn provider_request_error_retries_with_override_and_skips_context_window_exceeded() {
    struct StreamFailLlm {
        calls: AtomicUsize,
        emit_delta_first: bool,
        error: Mutex<Option<LlmError>>,
        limits: ModelLimits,
    }

    #[async_trait::async_trait]
    impl LlmProvider for StreamFailLlm {
        async fn generate_request(
            &self,
            _request: LlmRequest,
        ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let err = self
                .error
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| LlmError::ServerError {
                    status: 503,
                    message: "upstream down".into(),
                });
            let (tx, rx) = mpsc::unbounded_channel();
            if self.emit_delta_first {
                let _ = tx.send(LlmEvent::ContentDelta {
                    delta: "partial".into(),
                });
            }
            let _ = tx.send(LlmEvent::Failed {
                error: Box::new(err),
            });
            Ok(rx)
        }

        fn model_limits(&self) -> ModelLimits {
            self.limits.clone()
        }
    }

    struct ErrorRecoveryHooks {
        calls: AtomicUsize,
        seen_codes: Mutex<Vec<String>>,
        target_model: &'static str,
    }

    impl ErrorRecoveryHooks {
        fn new(target_model: &'static str) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                seen_codes: Mutex::new(Vec::new()),
                target_model,
            })
        }
    }

    #[async_trait::async_trait]
    impl TurnHooks for ErrorRecoveryHooks {
        async fn emit_provider_request_error(
            &self,
            ctx: RuntimeProviderRequestErrorContext,
        ) -> Result<ProviderRequestErrorEffect, RuntimePortError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.seen_codes
                .lock()
                .unwrap()
                .push(ctx.error().code.clone());
            Ok(ProviderRequestErrorEffect::RetryWithEffect(
                ProviderRequestEffect::OverrideModel {
                    profile_name: "backup".into(),
                    model_id: self.target_model.into(),
                },
            ))
        }
    }

    let backup_llm = Arc::new(CapturingLlm::new(
        "recovered via fallback",
        ModelLimits {
            max_input_tokens: 64_000,
            max_output_tokens: 16_384,
        },
    ));
    let resolver = || {
        Arc::new(SingleModelResolver {
            profile_name: "backup",
            model_id: "fallback",
            provider_kind: "fallback",
            llm: backup_llm.clone(),
        })
    };

    // Part A: async pre-output RateLimited (LlmEvent::Failed) recovers via larger fallback model
    // without clamping max_output_tokens to the primary's cap and without persisting ErrorOccurred.
    let hooks = ErrorRecoveryHooks::new("fallback");
    let harness = TestSessionBuilder::new(Arc::new(StreamFailLlm {
        calls: AtomicUsize::new(0),
        emit_delta_first: false,
        error: Mutex::new(Some(LlmError::RateLimited {
            status: 429,
            retry_after_ms: Some(100),
            message: "rate limited".into(),
        })),
        limits: ModelLimits {
            max_input_tokens: 16_000,
            max_output_tokens: 4_096,
        },
    }))
    .provider_resolver(resolver())
    .turn_hooks(hooks.clone())
    .build()
    .await;

    let result = harness
        .submit("recover please".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(result.output.unwrap().text, "recovered via fallback");
    assert_eq!(hooks.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        hooks.seen_codes.lock().unwrap().as_slice(),
        &["rate_limited"]
    );
    assert_eq!(
        backup_llm
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.max_output_tokens)
            .collect::<Vec<_>>(),
        vec![Some(16_384)],
        "fallback model must not inherit the smaller primary model's max_output_tokens cap"
    );
    let durable = harness.store.replay_events(harness.id()).await.unwrap();
    assert!(
        !durable
            .iter()
            .any(|e| matches!(e.payload, DurableEventPayload::ErrorOccurred { .. })),
        "recovered attempt must not persist ErrorOccurred"
    );

    // Part B: ContextWindowExceeded bypasses provider_request_error
    let cwe_hooks = ErrorRecoveryHooks::new("fallback");
    let cwe_harness = TestSessionBuilder::new(Arc::new(StreamFailLlm {
        calls: AtomicUsize::new(0),
        emit_delta_first: false,
        error: Mutex::new(Some(LlmError::ContextWindowExceeded {
            message: "too long".into(),
        })),
        limits: ModelLimits::testing(4096),
    }))
    .context(ContextSettings {
        auto_compact_enabled: false,
        ..Default::default()
    })
    .turn_hooks(cwe_hooks.clone())
    .build()
    .await;
    assert!(
        cwe_harness
            .submit("too long".into(), new_turn_id(), None)
            .await
            .unwrap()
            .wait()
            .await
            .unwrap()
            .output
            .is_err()
    );
    assert_eq!(cwe_hooks.calls.load(Ordering::SeqCst), 0);

    // Part C: mid-stream failure after partial output must NOT invoke provider_request_error
    let mid_hooks = ErrorRecoveryHooks::new("fallback");
    let mid_harness = TestSessionBuilder::new(Arc::new(StreamFailLlm {
        calls: AtomicUsize::new(0),
        emit_delta_first: true,
        error: Mutex::new(Some(LlmError::ServerError {
            status: 503,
            message: "dropped mid-stream".into(),
        })),
        limits: ModelLimits::testing(4096),
    }))
    .provider_resolver(resolver())
    .turn_hooks(mid_hooks.clone())
    .build()
    .await;
    assert!(
        mid_harness
            .submit("partial then fail".into(), new_turn_id(), None)
            .await
            .unwrap()
            .wait()
            .await
            .unwrap()
            .output
            .is_err()
    );
    assert_eq!(mid_hooks.calls.load(Ordering::SeqCst), 0);

    // Part D: unresolved RetryWithEffect(OverrideModel) fails immediately rather than
    // silently retrying the failed primary model.
    let bad_primary = Arc::new(StreamFailLlm {
        calls: AtomicUsize::new(0),
        emit_delta_first: false,
        error: Mutex::new(Some(LlmError::ServerError {
            status: 503,
            message: "upstream down".into(),
        })),
        limits: ModelLimits::testing(4096),
    });
    let bad_hooks = ErrorRecoveryHooks::new("nonexistent-model");
    let bad_harness = TestSessionBuilder::new(bad_primary.clone())
        .provider_resolver(resolver())
        .turn_hooks(bad_hooks.clone())
        .build()
        .await;
    assert!(
        bad_harness
            .submit("bad fallback".into(), new_turn_id(), None)
            .await
            .unwrap()
            .wait()
            .await
            .unwrap()
            .output
            .is_err()
    );
    assert_eq!(bad_hooks.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        bad_primary.calls.load(Ordering::SeqCst),
        1,
        "unresolved fallback model must not retry the already-failed primary model"
    );
}

#[tokio::test]
async fn externalizes_user_and_tool_images_into_session_blobs_and_hydrates_for_provider() {
    use astrcode_core::{
        blob::InlineOrBlob, llm::LlmContent, message_attachment::MessageAttachment,
        tool::read_image::ReadToolInlinePayload,
    };
    use astrcode_storage::SessionBlobStore;
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};

    let user_raw = b"\x89PNG\r\n\x1a\nuser-image-payload".to_vec();
    let user_b64 = BASE64_STANDARD.encode(&user_raw);
    let tool_raw = b"\x89PNG\r\n\x1a\ntool-read-image-payload".to_vec();
    let tool_b64 = BASE64_STANDARD.encode(&tool_raw);

    struct CapturingImageLlm {
        requests: Mutex<Vec<LlmRequest>>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for CapturingImageLlm {
        fn model_limits(&self) -> ModelLimits {
            ModelLimits::testing(16_384)
        }

        async fn generate_request(
            &self,
            request: LlmRequest,
        ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
            let mut guard = self.requests.lock().unwrap();
            let call_index = guard.len();
            guard.push(request);
            drop(guard);

            let (tx, rx) = mpsc::unbounded_channel();
            if call_index == 0 {
                let _ = tx.send(LlmEvent::ToolCallStart {
                    call_id: "call-img-1".into(),
                    name: "read_image".into(),
                    arguments: "{}".into(),
                });
                let _ = tx.send(LlmEvent::Done {
                    finish_reason: "tool_calls".into(),
                });
            } else {
                let _ = tx.send(LlmEvent::ContentDelta {
                    delta: "both images verified".into(),
                });
                let _ = tx.send(LlmEvent::Done {
                    finish_reason: "stop".into(),
                });
            }
            Ok(rx)
        }
    }

    let llm = Arc::new(CapturingImageLlm {
        requests: Mutex::new(Vec::new()),
    });
    let tool_payload = ReadToolInlinePayload::image("image/png", tool_b64.clone())
        .to_content_string()
        .unwrap();
    let tool = Arc::new(PlannedEchoTool {
        name: "read_image",
        mode: ExecutionMode::Parallel,
        plan_resources: Vec::new(),
        calls: Arc::new(AtomicUsize::new(0)),
        payload: tool_payload,
        panic_message: None,
        gate: None,
    });

    let harness = TestSessionBuilder::new(llm.clone())
        .tool_catalog(Arc::new(StaticCatalog(vec![tool])))
        .build()
        .await;

    let turn = harness
        .submit(
            UserInput {
                text: "inspect images".into(),
                attachments: vec![MessageAttachment::image_png("prompt.png", user_b64.clone())],
            },
            new_turn_id(),
            None,
        )
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(turn.output.unwrap().text, "both images verified");

    // 1. Durable events must contain compact blob refs, never raw base64 payloads.
    let events = harness.store.replay_events(harness.id()).await.unwrap();
    let user_blob_ref = events
        .iter()
        .find_map(|stored| match &stored.event.payload {
            DurableEventPayload::UserMessage { attachments, .. } => {
                assert_eq!(attachments.len(), 1);
                assert!(
                    attachments[0].inline_content().is_none(),
                    "durable UserMessage must not inline image base64"
                );
                attachments[0].blob_ref().cloned()
            },
            _ => None,
        })
        .expect("UserMessage must carry externalized blob_ref");
    assert_eq!(
        harness
            .store
            .read_session_blob(harness.id(), &user_blob_ref.blob_id)
            .await
            .unwrap(),
        user_raw
    );

    let (tool_blob_ref, tool_media_type) = events
        .iter()
        .find_map(|stored| match &stored.event.payload {
            DurableEventPayload::ToolCallSettled { result, .. } => {
                assert!(
                    ReadToolInlinePayload::parse_image(&result.content).is_none(),
                    "durable ToolCallSettled must not inline image base64"
                );
                ReadToolInlinePayload::parse_image_blob(&result.content)
            },
            _ => None,
        })
        .expect("ToolCallSettled must carry image blob reference");
    assert_eq!(tool_media_type, "image/png");
    assert_eq!(tool_blob_ref.byte_len, tool_raw.len() as u64);
    assert_eq!(
        harness
            .store
            .read_session_blob(harness.id(), &tool_blob_ref.blob_id)
            .await
            .unwrap(),
        tool_raw
    );

    // 2. SessionReadModel keeps compact blob ref in memory instead of megabytes of base64.
    let read_model = harness.read_model().await.unwrap();
    assert!(read_model.model_context.messages.iter().any(|entry| {
        entry.message.content.iter().any(|block| {
            matches!(
                block,
                LlmContent::Image {
                    source: InlineOrBlob::Blob(blob),
                    ..
                } if blob.blob_id == user_blob_ref.blob_id
            )
        })
    }));

    // 3. Outbound LlmRequests sent to provider must hydrate BOTH user & tool images to base64.
    let captured = llm.requests.lock().unwrap();
    assert_eq!(captured.len(), 2);
    assert!(captured[0].messages.iter().any(|msg| {
        msg.content.iter().any(|block| {
            matches!(
                block,
                LlmContent::Image {
                    source: InlineOrBlob::Inline(base64),
                    media_type,
                    filename,
                } if base64 == &user_b64
                    && media_type == "image/png"
                    && filename.as_deref() == Some("prompt.png")
            )
        })
    }));
    assert!(captured[1].messages.iter().any(|msg| {
        msg.content.iter().any(|block| match block {
            LlmContent::ToolResult { content, .. } => {
                ReadToolInlinePayload::parse_image(content)
                    == Some((tool_b64.clone(), "image/png".into()))
            },
            _ => false,
        })
    }));
}
