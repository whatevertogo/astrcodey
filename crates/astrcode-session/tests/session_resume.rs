//! Session 跨实例恢复时 extra_system_prompt 不丢失。

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use astrcode_core::{
    event::{PersistedSystemPrompt, SystemPromptSource},
    hooks::{
        LifecycleEvent, PromptContributions, RuntimeLifecycleContext, RuntimePromptBuildContext,
    },
    llm::{LlmError, LlmEvent, LlmProvider, ModelLimits, testing::NeverLlm},
    runtime_ports::{
        PromptContributor, RuntimePortError, ToolCatalogProvider, ToolCatalogScope,
        ToolCatalogSnapshot, TurnHooks,
    },
    tool::{
        SessionToolSelection, Tool, ToolDefinition, ToolError, ToolExecutionContext, ToolOrigin,
    },
    types::{SessionId, ToolCallId, new_turn_id},
};
use astrcode_session::{Session, SessionRuntimeState};
use astrcode_storage::{EventReader, SessionStore, in_memory::InMemoryEventStore};
use tokio::sync::mpsc;

mod common;
use common::TestSessionBuilder;

#[derive(Default)]
struct RecordingToolsLlm {
    requested_tools: Mutex<Vec<String>>,
}

struct FailingPromptContributor;

struct ReadWriteToolCatalog;
struct NamedTool(&'static str);
struct RecordingLifecycleHooks(AtomicUsize);

#[async_trait::async_trait]
impl TurnHooks for RecordingLifecycleHooks {
    async fn emit_lifecycle(
        &self,
        event: LifecycleEvent,
        _ctx: RuntimeLifecycleContext,
    ) -> Result<(), RuntimePortError> {
        if event == LifecycleEvent::SessionStart {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl ToolCatalogProvider for ReadWriteToolCatalog {
    fn revision(&self) -> u64 {
        1
    }

    async fn tool_catalog(
        &self,
        _scope: &ToolCatalogScope,
    ) -> Result<ToolCatalogSnapshot, RuntimePortError> {
        Ok(ToolCatalogSnapshot::complete(
            self.revision(),
            vec![Arc::new(NamedTool("read")), Arc::new(NamedTool("write"))],
        ))
    }
}

#[async_trait::async_trait]
impl Tool for NamedTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.0.into(),
            description: String::new(),
            parameters: serde_json::json!({"type": "object"}),
            strict: false,
            origin: ToolOrigin::Extension,
        }
    }

    async fn plan(
        &self,
        _arguments: &serde_json::Value,
        _ctx: &astrcode_core::tool::ToolPlanningContext,
    ) -> Result<astrcode_core::tool::access::ToolPlan, ToolError> {
        Ok(astrcode_core::tool::access::ToolPlan::default())
    }

    async fn execute(
        &self,
        _arguments: serde_json::Value,
        _ctx: &ToolExecutionContext,
    ) -> Result<astrcode_core::tool::ToolExecutionResult, ToolError> {
        unreachable!("selection test does not execute tools")
    }
}

#[async_trait::async_trait]
impl PromptContributor for FailingPromptContributor {
    async fn collect_prompt_contributions(
        &self,
        _ctx: RuntimePromptBuildContext,
    ) -> Result<PromptContributions, RuntimePortError> {
        Err(RuntimePortError::Internal(
            "intentional prompt failure".into(),
        ))
    }
}

#[async_trait::async_trait]
impl LlmProvider for RecordingToolsLlm {
    async fn generate_request(
        &self,
        request: astrcode_core::llm::LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        *self.requested_tools.lock().unwrap() =
            request.tools.iter().map(|tool| tool.name.clone()).collect();
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(LlmEvent::ContentDelta {
            delta: "done".into(),
        })
        .unwrap();
        tx.send(LlmEvent::Done {
            finish_reason: "stop".into(),
        })
        .unwrap();
        Ok(rx)
    }

    fn model_limits(&self) -> ModelLimits {
        ModelLimits::testing(4096)
    }
}

fn never_llm() -> Arc<dyn LlmProvider> {
    Arc::new(NeverLlm::new("test does not run a turn"))
}

fn runtime(session_id: SessionId, store: Arc<InMemoryEventStore>) -> Arc<SessionRuntimeState> {
    let store_port: Arc<dyn SessionStore> = store;
    Arc::new(SessionRuntimeState::new(session_id, store_port))
}

#[tokio::test]
async fn reopen_restores_native_extra_system_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let working_dir = dir.path().to_string_lossy().into_owned();
    let session_a = TestSessionBuilder::new(never_llm())
        .working_dir(working_dir)
        .extra_system_prompt("child agent body")
        .build()
        .await;
    let sid = session_a.id().clone();
    let store = Arc::clone(&session_a.store);
    let caps = Arc::clone(&session_a.services);

    let state_after_first = session_a.read_model().await.unwrap();
    assert_eq!(
        state_after_first.system_prompt.extra.as_deref(),
        Some("child agent body"),
    );

    // 模拟跨进程重启：丢弃 session_a，开新 runtime + Session 实例
    drop(session_a);
    let session_b = Session::open(runtime(sid, store), caps).await.unwrap();
    let state_after_second = session_b.read_model().await.unwrap();
    assert_eq!(
        state_after_second.system_prompt.extra.as_deref(),
        Some("child agent body"),
        "extra_system_prompt must survive reopening the session",
    );
}

#[tokio::test]
async fn child_tool_selection_stays_within_parent_boundary_and_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let working_dir = dir.path().to_string_lossy().into_owned();
    let llm = Arc::new(RecordingToolsLlm::default());
    let provider: Arc<dyn LlmProvider> = llm.clone();
    let parent = TestSessionBuilder::new(provider)
        .working_dir(working_dir.clone())
        .tool_catalog(Arc::new(ReadWriteToolCatalog))
        .tool_selection(SessionToolSelection::Only {
            names: vec!["write".into(), "read".into()],
        })
        .build()
        .await;

    let direct_child = TestSessionBuilder::new(never_llm())
        .working_dir(working_dir.clone())
        .store(Arc::clone(&parent.store))
        .services(Arc::clone(&parent.services))
        .parent_session_id(parent.id().clone())
        .build()
        .await;
    assert_eq!(
        direct_child
            .read_model()
            .await
            .unwrap()
            .identity
            .tool_selection,
        SessionToolSelection::Only {
            names: vec!["read".into(), "write".into()]
        },
        "every child creation path must persist the inherited parent boundary",
    );

    let child = parent
        .spawn_child(astrcode_session::SpawnChildParams {
            working_dir,
            model_id: "mock-model".into(),
            model_override: None,
            agent_name: "worker".into(),
            task: "test selection boundary".into(),
            extra_system_prompt: None,
            tool_selection: Some(SessionToolSelection::All {
                except: vec!["read".into()],
            }),
            source_extension: None,
            tool_call_id: Some(ToolCallId::new("call-1")),
            initial_system_prompt: None,
            fork_seed: None,
        })
        .await
        .unwrap();
    assert_eq!(
        child.read_model().await.unwrap().identity.tool_selection,
        SessionToolSelection::Only {
            names: vec!["write".into()]
        }
    );

    let effective = child
        .configure_tools(SessionToolSelection::All {
            except: vec!["write".into()],
        })
        .await
        .unwrap();
    assert_eq!(
        effective,
        SessionToolSelection::Only {
            names: vec!["read".into()]
        }
    );

    let child_id = child.id().clone();
    drop(child);
    let reopened = Session::open(
        runtime(child_id, Arc::clone(&parent.store)),
        Arc::clone(&parent.services),
    )
    .await
    .unwrap();
    assert_eq!(
        reopened.read_model().await.unwrap().identity.tool_selection,
        SessionToolSelection::Only {
            names: vec!["read".into()]
        }
    );

    parent
        .configure_tools(SessionToolSelection::Only {
            names: vec!["write".into()],
        })
        .await
        .unwrap();
    let result = reopened
        .submit("verify effective tools".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(
        result.output.is_ok(),
        "the reopened child turn should complete: {:?}",
        result.output
    );
    assert!(
        llm.requested_tools.lock().unwrap().is_empty(),
        "a reopened child must not retain tools removed from its parent boundary",
    );
}

#[tokio::test]
async fn parent_and_spawned_child_each_emit_session_start_once() {
    let dir = tempfile::tempdir().unwrap();
    let working_dir = dir.path().to_string_lossy().into_owned();
    let hooks = Arc::new(RecordingLifecycleHooks(AtomicUsize::new(0)));
    let parent = TestSessionBuilder::new(never_llm())
        .working_dir(working_dir.clone())
        .turn_hooks(hooks.clone())
        .build()
        .await;

    parent
        .ensure_lifecycle_initialized(LifecycleEvent::SessionStart)
        .await
        .unwrap();
    parent
        .ensure_lifecycle_initialized(LifecycleEvent::SessionResume)
        .await
        .unwrap();
    let child = parent
        .spawn_child(astrcode_session::SpawnChildParams {
            working_dir,
            model_id: "mock-model".into(),
            model_override: None,
            agent_name: "worker".into(),
            task: "verify lifecycle".into(),
            extra_system_prompt: None,
            tool_selection: None,
            source_extension: None,
            tool_call_id: Some(ToolCallId::new("call-lifecycle")),
            initial_system_prompt: None,
            fork_seed: None,
        })
        .await
        .unwrap();
    child
        .ensure_lifecycle_initialized(LifecycleEvent::SessionResume)
        .await
        .unwrap();

    assert_eq!(hooks.0.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn prompt_failure_does_not_create_session() {
    let store = Arc::new(InMemoryEventStore::new());
    let error = match TestSessionBuilder::new(never_llm())
        .store(Arc::clone(&store))
        .prompt_contributor(Arc::new(FailingPromptContributor))
        .try_build()
        .await
    {
        Ok(_) => panic!("prompt contribution failure must reject session creation"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("intentional prompt failure"));
    assert!(store.list_sessions().await.unwrap().is_empty());
}

#[tokio::test]
async fn inherited_initial_prompt_survives_initialization_and_reopen() {
    let inherited = PersistedSystemPrompt {
        text: "[Identity]\n  inherited".into(),
        fingerprint: "inherited-fingerprint".into(),
        extra_system_prompt: Some("child body".into()),
        source: SystemPromptSource::Inherited,
    };
    let session = TestSessionBuilder::new(never_llm())
        .initial_system_prompt(inherited.clone())
        .build()
        .await;

    assert_eq!(
        session
            .store
            .replay_events(session.id())
            .await
            .unwrap()
            .len(),
        1
    );
    let model = session.read_model().await.unwrap();
    assert_eq!(model.system_prompt.text, inherited.text);
    assert_eq!(model.system_prompt.source, SystemPromptSource::Inherited);

    let reopened = Session::open(
        runtime(session.id().clone(), Arc::clone(&session.store)),
        Arc::clone(&session.services),
    )
    .await
    .unwrap();
    let reopened_model = reopened.read_model().await.unwrap();
    assert_eq!(
        reopened_model.system_prompt.extra.as_deref(),
        inherited.extra_system_prompt.as_deref()
    );
    assert_eq!(
        reopened_model.system_prompt.source,
        SystemPromptSource::Inherited
    );
}

struct RecordingLlm {
    requests: Mutex<Vec<astrcode_core::llm::LlmRequest>>,
    first_call_tool: Option<&'static str>,
    native_deferred: bool,
}

impl RecordingLlm {
    fn new(first_call_tool: Option<&'static str>, native_deferred: bool) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            first_call_tool,
            native_deferred,
        })
    }
}

#[async_trait::async_trait]
impl LlmProvider for RecordingLlm {
    async fn generate_request(
        &self,
        request: astrcode_core::llm::LlmRequest,
    ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
        let call_index = {
            let mut guard = self.requests.lock().unwrap();
            guard.push(request);
            guard.len()
        };
        let (tx, rx) = mpsc::unbounded_channel();
        if call_index == 1
            && let Some(tool_name) = self.first_call_tool
        {
            let _ = tx.send(LlmEvent::ToolCallStart {
                call_id: "call-1".into(),
                name: tool_name.into(),
                arguments: "{}".into(),
            });
            let _ = tx.send(LlmEvent::ToolCallArgumentsCompleted {
                call_id: "call-1".into(),
            });
            let _ = tx.send(LlmEvent::Done {
                finish_reason: "tool_use".into(),
            });
        } else {
            let _ = tx.send(LlmEvent::ContentDelta { delta: "ok".into() });
            let _ = tx.send(LlmEvent::Done {
                finish_reason: "stop".into(),
            });
        }
        Ok(rx)
    }

    fn supports_native_deferred_tools(&self) -> bool {
        self.native_deferred
    }

    fn model_limits(&self) -> ModelLimits {
        ModelLimits::testing(8192)
    }
}

async fn run_turn(session: &Session, text: &str) {
    session
        .submit(text.into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .output
        .unwrap();
}

#[tokio::test]
async fn prompt_cache_preserves_deferred_tools_frozen_prompt_and_ephemeral_prefix() {
    use astrcode_core::{
        hooks::{ProviderRequestEffect, RuntimeProviderContext},
        llm::{LlmCachePolicy, LlmMessage, LlmRole},
        runtime_ports::ProviderRequestPreparation,
        tool::{ToolExecutionResult, ToolPromptMetadata, ToolResult},
    };

    struct DeferredTool {
        name: &'static str,
        discover: &'static [&'static str],
    }

    #[async_trait::async_trait]
    impl Tool for DeferredTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.name.into(),
                description: self.name.into(),
                parameters: serde_json::json!({"type": "object"}),
                strict: false,
                origin: ToolOrigin::Extension,
            }
        }

        fn prompt_metadata(&self) -> Option<ToolPromptMetadata> {
            let meta = ToolPromptMetadata::default();
            Some(if self.discover.is_empty() {
                meta.deferred_discovery_group("mcp")
            } else {
                meta.deferred_discovery_gate("mcp")
            })
        }

        async fn plan(
            &self,
            _arguments: &serde_json::Value,
            _ctx: &astrcode_core::tool::ToolPlanningContext,
        ) -> Result<astrcode_core::tool::access::ToolPlan, ToolError> {
            Ok(astrcode_core::tool::access::ToolPlan::default())
        }

        async fn execute(
            &self,
            _arguments: serde_json::Value,
            _ctx: &ToolExecutionContext,
        ) -> Result<ToolExecutionResult, ToolError> {
            Ok(if self.discover.is_empty() {
                ToolExecutionResult::completed(ToolResult::success("ok"))
            } else {
                ToolExecutionResult::completed_with_discovered_tools(
                    ToolResult::success("loaded"),
                    self.discover.iter().map(|&n| n.to_string()).collect(),
                )
            })
        }
    }

    struct DeferredCatalog;

    #[async_trait::async_trait]
    impl ToolCatalogProvider for DeferredCatalog {
        fn revision(&self) -> u64 {
            1
        }

        async fn tool_catalog(
            &self,
            _scope: &ToolCatalogScope,
        ) -> Result<ToolCatalogSnapshot, RuntimePortError> {
            Ok(ToolCatalogSnapshot::complete(
                1,
                vec![
                    Arc::new(DeferredTool {
                        name: "mcp__demo__alpha",
                        discover: &[],
                    }),
                    Arc::new(NamedTool("read")),
                    Arc::new(DeferredTool {
                        name: "mcp__demo__zeta",
                        discover: &[],
                    }),
                    Arc::new(DeferredTool {
                        name: "tool_search_tool",
                        discover: &["mcp__demo__zeta", "mcp__demo__alpha"],
                    }),
                ],
            ))
        }
    }

    struct ChangingPrompt(AtomicUsize);

    #[async_trait::async_trait]
    impl PromptContributor for ChangingPrompt {
        async fn collect_prompt_contributions(
            &self,
            _ctx: RuntimePromptBuildContext,
        ) -> Result<PromptContributions, RuntimePortError> {
            let v = self.0.fetch_add(1, Ordering::SeqCst);
            Ok(PromptContributions {
                additional_instructions: vec![format!("note-v{v}")],
                ..PromptContributions::default()
            })
        }
    }

    struct EphemeralAppendHook;

    #[async_trait::async_trait]
    impl TurnHooks for EphemeralAppendHook {
        async fn prepare_provider_request(
            &self,
            _ctx: RuntimeProviderContext,
        ) -> Result<ProviderRequestPreparation, RuntimePortError> {
            Ok(ProviderRequestPreparation::from_effect(
                ProviderRequestEffect::AppendMessages {
                    messages: vec![LlmMessage::user("<memory_recall>ephemeral</memory_recall>")],
                },
            ))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let working_dir = dir.path().to_string_lossy().into_owned();
    let llm = RecordingLlm::new(Some("tool_search_tool"), false);
    let session = TestSessionBuilder::new(llm.clone())
        .working_dir(working_dir.clone())
        .tool_catalog(Arc::new(DeferredCatalog))
        .prompt_contributor(Arc::new(ChangingPrompt(AtomicUsize::new(0))))
        .turn_hooks(Arc::new(EphemeralAppendHook))
        .build()
        .await;

    // Turn 1: 激活 zeta -> alpha 并锁定 system_prompt。
    run_turn(&session, "discover mcp").await;

    // 重启后 Turn 2: 激活顺序与冻结 system_prompt 保持不变，瞬态尾巴位于 durable_prefix_len 之外。
    let sid = session.id().clone();
    let (store, services) = (Arc::clone(&session.store), Arc::clone(&session.services));
    drop(session);
    let reopened = Session::open(runtime(sid, store), services).await.unwrap();
    run_turn(&reopened, "use mcp").await;

    // 重新配置工具边界解锁 system_prompt，Turn 3 刷新。
    reopened
        .configure_tools(SessionToolSelection::Only {
            names: vec!["read".into()],
        })
        .await
        .unwrap();
    run_turn(&reopened, "after reconfig").await;

    {
        let requests = llm.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);

        let names =
            |i: usize| -> Vec<&str> { requests[i].tools.iter().map(|t| t.name.as_str()).collect() };
        let sys = |i: usize| -> String {
            requests[i]
                .messages
                .iter()
                .filter(|m| m.role == LlmRole::System)
                .map(|m| m.joined_display_text("\n"))
                .collect::<Vec<_>>()
                .join("\n")
        };

        assert_eq!(names(0), vec!["read", "tool_search_tool"]);
        assert_eq!(
            names(1),
            vec![
                "read",
                "tool_search_tool",
                "mcp__demo__zeta",
                "mcp__demo__alpha"
            ]
        );
        assert_eq!(names(2), names(1));
        assert_eq!(sys(0), sys(2));
        assert_ne!(sys(2), sys(3));
        assert!(sys(0).contains("Listed as name + summary until loaded"));

        for req in requests.iter() {
            assert!(req.messages.iter().all(|m| {
                !m.joined_display_text("\n")
                    .contains("<available-deferred-tools>")
            }));
            assert_eq!(
                req.cache_policy,
                LlmCachePolicy::ConversationPrefix {
                    durable_prefix_len: req.messages.len() - 1,
                }
            );
        }
    }

    // 原生 defer_loading provider：发现工具与重启后顶层 tools[]/deferred_tools[] 均保持静态不变，
    // 新工具通过 tool_result 消息中的 ToolReference 块在尾部展开。
    let native_llm = RecordingLlm::new(Some("tool_search_tool"), true);
    let native_session = TestSessionBuilder::new(native_llm.clone())
        .working_dir(working_dir)
        .tool_catalog(Arc::new(DeferredCatalog))
        .build()
        .await;
    run_turn(&native_session, "discover native").await;
    let sid = native_session.id().clone();
    let (store, services) = (
        Arc::clone(&native_session.store),
        Arc::clone(&native_session.services),
    );
    drop(native_session);
    let reopened = Session::open(runtime(sid, store), services).await.unwrap();
    run_turn(&reopened, "after reopen").await;

    let native_reqs = native_llm.requests.lock().unwrap();
    assert_eq!(native_reqs.len(), 3);
    for req in native_reqs.iter() {
        let eager: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        let deferred: Vec<&str> = req.deferred_tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(eager, vec!["read", "tool_search_tool"]);
        assert_eq!(deferred, vec!["mcp__demo__alpha", "mcp__demo__zeta"]);
    }
    let refs: Vec<&str> = native_reqs[1]
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|c| match c {
            astrcode_core::llm::LlmContent::ToolReference { tool_name } => Some(tool_name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(refs, vec!["mcp__demo__zeta", "mcp__demo__alpha"]);
}

#[tokio::test]
async fn prompt_build_receives_source_extension_and_parent_session_id() {
    #[derive(Default)]
    struct CapturingContributor {
        seen: Mutex<Vec<(Option<String>, Option<SessionId>)>>,
    }
    #[async_trait::async_trait]
    impl PromptContributor for CapturingContributor {
        async fn collect_prompt_contributions(
            &self,
            ctx: RuntimePromptBuildContext,
        ) -> Result<PromptContributions, RuntimePortError> {
            self.seen.lock().unwrap().push((
                ctx.payload().source_extension().map(str::to_owned),
                ctx.payload().parent_session_id().cloned(),
            ));
            Ok(PromptContributions::default())
        }
    }

    let contributor = Arc::new(CapturingContributor::default());
    let store = Arc::new(InMemoryEventStore::new());
    let parent = TestSessionBuilder::new(never_llm())
        .store(Arc::clone(&store))
        .build()
        .await;
    let parent_id = parent.id().clone();
    let _channel_session = TestSessionBuilder::new(never_llm())
        .store(store)
        .source_extension("astrcode-channels")
        .parent_session_id(parent_id.clone())
        .prompt_contributor(contributor.clone())
        .build()
        .await;

    let seen = contributor.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0.as_deref(), Some("astrcode-channels"));
    assert_eq!(seen[0].1.as_ref(), Some(&parent_id));
}

#[tokio::test]
async fn inherited_prompt_unlocks_and_refreshes_after_compaction() {
    struct StaticPromptContributor(&'static str);
    #[async_trait::async_trait]
    impl PromptContributor for StaticPromptContributor {
        async fn collect_prompt_contributions(
            &self,
            _ctx: RuntimePromptBuildContext,
        ) -> Result<PromptContributions, RuntimePortError> {
            Ok(PromptContributions {
                additional_instructions: vec![self.0.to_owned()],
                ..Default::default()
            })
        }
    }

    let inherited = PersistedSystemPrompt {
        text: "[Identity]\n  stale-inherited".into(),
        fingerprint: "inherited-fp".into(),
        extra_system_prompt: None,
        source: SystemPromptSource::Inherited,
    };
    let llm = RecordingLlm::new(None, false);
    let session = TestSessionBuilder::new(llm.clone())
        .initial_system_prompt(inherited)
        .prompt_contributor(Arc::new(StaticPromptContributor("FRESH-POST-COMPACT")))
        .build()
        .await;

    // Before compaction, Inherited stays frozen even across turns.
    let handle = session
        .submit(
            astrcode_core::user_input::UserInput::text_only("turn before compact"),
            new_turn_id(),
            None,
        )
        .await
        .unwrap();
    let _ = handle.wait().await;
    assert_eq!(
        session.read_model().await.unwrap().system_prompt.source,
        SystemPromptSource::Inherited
    );

    // Emit a compaction rewrite so prompt_locked unlocks and compactions is non-empty.
    let model = session.read_model().await.unwrap();
    let source_seq = model.stats.last_seq;
    let prefix = astrcode_core::llm::provider_transcript_shared(
        model
            .model_context
            .messages
            .iter()
            .map(|m| Arc::clone(&m.message))
            .collect(),
    );
    let fp =
        astrcode_core::event::transcript_prefix_fingerprint(&model.system_prompt.text, &prefix)
            .unwrap();
    session
        .emit_durable(
            None,
            astrcode_core::event::DurableEventPayload::TranscriptRewritten {
                source_seq,
                source_fingerprint: fp,
                messages: vec![astrcode_core::llm::TranscriptMessage {
                    message: astrcode_core::llm::LlmMessage::user("compacted summary"),
                    message_id: None,
                    origin: None,
                }],
                reason: astrcode_core::event::TranscriptRewriteReason::Compaction(
                    astrcode_core::event::CompactionDetails {
                        trigger: "manual".into(),
                        pre_tokens: 100,
                        post_tokens: 20,
                        summary: "compacted summary".into(),
                        transcript_path: None,
                        strategy: astrcode_core::compaction::CompactStrategy::Manual {
                            keep_recent_turns: None,
                        },
                    },
                ),
            },
        )
        .await
        .unwrap();

    // Next turn refreshes system prompt from PromptContributor.
    let handle = session
        .submit(
            astrcode_core::user_input::UserInput::text_only("turn after compact"),
            new_turn_id(),
            None,
        )
        .await
        .unwrap();
    let _ = handle.wait().await;
    let updated = session.read_model().await.unwrap();
    assert_eq!(updated.system_prompt.source, SystemPromptSource::Native);
    assert!(updated.system_prompt.text.contains("FRESH-POST-COMPACT"));
}
