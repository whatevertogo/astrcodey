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
            request.tools.into_iter().map(|tool| tool.name).collect();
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
    let session_a = TestSessionBuilder::new(never_llm())
        .working_dir(".")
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
    let llm = Arc::new(RecordingToolsLlm::default());
    let provider: Arc<dyn LlmProvider> = llm.clone();
    let parent = TestSessionBuilder::new(provider)
        .working_dir(".")
        .tool_catalog(Arc::new(ReadWriteToolCatalog))
        .tool_selection(SessionToolSelection::Only {
            names: vec!["write".into(), "read".into()],
        })
        .build()
        .await;

    let direct_child = TestSessionBuilder::new(never_llm())
        .working_dir(".")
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
            working_dir: ".".into(),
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
    let hooks = Arc::new(RecordingLifecycleHooks(AtomicUsize::new(0)));
    let parent = TestSessionBuilder::new(never_llm())
        .working_dir(".")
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
            working_dir: ".".into(),
            model_id: "mock-model".into(),
            model_override: None,
            agent_name: "worker".into(),
            task: "verify lifecycle".into(),
            extra_system_prompt: None,
            tool_selection: None,
            source_extension: None,
            tool_call_id: Some(ToolCallId::new("call-lifecycle")),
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
        .working_dir(".")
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
        .working_dir(".")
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

#[tokio::test]
async fn deferred_mcp_tools_persist_in_activation_order_without_trailing_system_reminder() {
    use astrcode_core::{
        llm::{LlmRequest, LlmRole},
        tool::{ToolExecutionResult, ToolPromptMetadata, ToolResult},
    };

    struct DeferredTool {
        name: &'static str,
        gate: bool,
        discover: Vec<&'static str>,
    }

    #[async_trait::async_trait]
    impl Tool for DeferredTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.name.into(),
                description: format!("tool {}", self.name),
                parameters: serde_json::json!({"type": "object"}),
                strict: false,
                origin: ToolOrigin::Extension,
            }
        }

        fn prompt_metadata(&self) -> Option<ToolPromptMetadata> {
            if self.gate {
                Some(ToolPromptMetadata::default().deferred_discovery_gate("mcp"))
            } else {
                Some(ToolPromptMetadata::default().deferred_discovery_group("mcp"))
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
        ) -> Result<ToolExecutionResult, ToolError> {
            if self.discover.is_empty() {
                Ok(ToolExecutionResult::completed(ToolResult::success("ok")))
            } else {
                Ok(ToolExecutionResult::completed_with_discovered_tools(
                    ToolResult::success("loaded"),
                    self.discover
                        .iter()
                        .map(|name| (*name).to_string())
                        .collect(),
                ))
            }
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
                        gate: false,
                        discover: vec![],
                    }),
                    Arc::new(NamedTool("read")),
                    Arc::new(DeferredTool {
                        name: "mcp__demo__zeta",
                        gate: false,
                        discover: vec![],
                    }),
                    Arc::new(DeferredTool {
                        name: "tool_search_tool",
                        gate: true,
                        discover: vec!["mcp__demo__zeta", "mcp__demo__alpha"],
                    }),
                ],
            ))
        }
    }

    struct ScriptedDeferredLlm {
        requests: Mutex<Vec<LlmRequest>>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for ScriptedDeferredLlm {
        async fn generate_request(
            &self,
            request: LlmRequest,
        ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
            let call_index = {
                let mut guard = self.requests.lock().unwrap();
                guard.push(request);
                guard.len()
            };
            let (tx, rx) = mpsc::unbounded_channel();
            if call_index == 1 {
                tx.send(LlmEvent::ToolCallStart {
                    call_id: "call-discover".into(),
                    name: "tool_search_tool".into(),
                    arguments: "{}".into(),
                })
                .unwrap();
                tx.send(LlmEvent::ToolCallArgumentsCompleted {
                    call_id: "call-discover".into(),
                })
                .unwrap();
                tx.send(LlmEvent::Done {
                    finish_reason: "tool_use".into(),
                })
                .unwrap();
            } else {
                tx.send(LlmEvent::ContentDelta {
                    delta: format!("reply-{call_index}"),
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
            ModelLimits::testing(8192)
        }
    }

    let llm = Arc::new(ScriptedDeferredLlm {
        requests: Mutex::new(Vec::new()),
    });
    let session = TestSessionBuilder::new(llm.clone())
        .working_dir(".")
        .tool_catalog(Arc::new(DeferredCatalog))
        .build()
        .await;

    // Turn 1: step 1 calls tool_search_tool -> activates zeta then alpha; step 2 completes.
    let turn1 = session
        .submit("discover mcp tools".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(turn1.output.is_ok(), "turn 1 failed: {:?}", turn1.output);

    // Reopen session from event store to confirm persistence across restarts.
    let sid = session.id().clone();
    let store = Arc::clone(&session.store);
    let services = Arc::clone(&session.services);
    drop(session);
    let reopened = Session::open(runtime(sid, store), services).await.unwrap();

    let turn2 = reopened
        .submit("use loaded tools".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(turn2.output.is_ok(), "turn 2 failed: {:?}", turn2.output);

    let requests = llm.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);

    let tool_names = |req: &LlmRequest| -> Vec<String> {
        req.tools.iter().map(|tool| tool.name.clone()).collect()
    };
    // Step 1: only non-deferred + gate tools are sent.
    assert_eq!(tool_names(&requests[0]), vec!["read", "tool_search_tool"]);
    // Step 2 & Turn 2 after reopen: activated deferred tools stay appended at the end in activation
    // order.
    assert_eq!(
        tool_names(&requests[1]),
        vec![
            "read",
            "tool_search_tool",
            "mcp__demo__zeta",
            "mcp__demo__alpha",
        ]
    );
    assert_eq!(tool_names(&requests[2]), tool_names(&requests[1]));

    // No trailing `<available-deferred-tools>` system reminder may ever be injected.
    for req in requests.iter() {
        assert!(
            req.messages.iter().all(|msg| !msg
                .joined_display_text("\n")
                .contains("<available-deferred-tools>")),
            "dynamic deferred-tools system reminder must not be injected"
        );
        let system_text: String = req
            .messages
            .iter()
            .filter(|msg| msg.role == LlmRole::System)
            .map(|msg| msg.joined_display_text("\n"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            system_text.contains("Listed by name only until loaded"),
            "static [Tool Summary] must document deferred MCP loading"
        );
    }
}

#[tokio::test]
async fn native_session_freezes_system_prompt_mid_session_until_tools_reconfigured() {
    use astrcode_core::llm::{LlmRequest, LlmRole};

    struct ChangingPromptContributor(AtomicUsize);

    #[async_trait::async_trait]
    impl PromptContributor for ChangingPromptContributor {
        async fn collect_prompt_contributions(
            &self,
            _ctx: RuntimePromptBuildContext,
        ) -> Result<PromptContributions, RuntimePortError> {
            let version = self.0.fetch_add(1, Ordering::SeqCst);
            Ok(PromptContributions {
                additional_instructions: vec![format!("dynamic-note-v{version}")],
                ..PromptContributions::default()
            })
        }
    }

    struct RecordingSystemPromptLlm {
        system_prompts: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for RecordingSystemPromptLlm {
        async fn generate_request(
            &self,
            request: LlmRequest,
        ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
            let system_text = request
                .messages
                .iter()
                .filter(|msg| msg.role == LlmRole::System)
                .map(|msg| msg.joined_display_text("\n"))
                .collect::<Vec<_>>()
                .join("\n---\n");
            self.system_prompts.lock().unwrap().push(system_text);
            let (tx, rx) = mpsc::unbounded_channel();
            tx.send(LlmEvent::ContentDelta { delta: "ok".into() })
                .unwrap();
            tx.send(LlmEvent::Done {
                finish_reason: "stop".into(),
            })
            .unwrap();
            Ok(rx)
        }

        fn model_limits(&self) -> ModelLimits {
            ModelLimits::testing(8192)
        }
    }

    let llm = Arc::new(RecordingSystemPromptLlm {
        system_prompts: Mutex::new(Vec::new()),
    });
    let session = TestSessionBuilder::new(llm.clone())
        .working_dir(".")
        .tool_catalog(Arc::new(ReadWriteToolCatalog))
        .prompt_contributor(Arc::new(ChangingPromptContributor(AtomicUsize::new(0))))
        .build()
        .await;

    // Turn 1 locks the system prompt after completion.
    session
        .submit("turn 1".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .output
        .unwrap();

    // Turn 2 must reuse Turn 1's exact system prompt even though PromptContributor would change.
    session
        .submit("turn 2".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .output
        .unwrap();

    // Reconfiguring tools explicitly unlocks the system prompt for Turn 3.
    session
        .configure_tools(SessionToolSelection::Only {
            names: vec!["read".into()],
        })
        .await
        .unwrap();
    session
        .submit("turn 3".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .output
        .unwrap();

    let prompts = llm.system_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 3);
    assert_eq!(
        prompts[0], prompts[1],
        "mid-session turn must keep frozen system prompt to preserve KV cache"
    );
    assert_ne!(
        prompts[1], prompts[2],
        "reconfiguring session tools must allow refreshing system prompt on next turn"
    );
}

#[tokio::test]
async fn ephemeral_provider_append_excludes_tail_from_durable_cache_prefix() {
    use astrcode_core::{
        hooks::{ProviderEvent, ProviderResult, RuntimeProviderContext},
        llm::{LlmCachePolicy, LlmMessage, LlmRequest},
    };

    struct AppendingHook;

    #[async_trait::async_trait]
    impl TurnHooks for AppendingHook {
        async fn emit_provider(
            &self,
            event: ProviderEvent,
            _ctx: RuntimeProviderContext,
        ) -> Result<ProviderResult, RuntimePortError> {
            if event == ProviderEvent::BeforeRequest {
                return Ok(ProviderResult::AppendMessages {
                    messages: vec![LlmMessage::user("<memory_recall>ephemeral</memory_recall>")],
                });
            }
            Ok(ProviderResult::Allow)
        }
    }

    struct RecordingCachePolicyLlm {
        requests: Mutex<Vec<LlmRequest>>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for RecordingCachePolicyLlm {
        async fn generate_request(
            &self,
            request: LlmRequest,
        ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
            self.requests.lock().unwrap().push(request);
            let (tx, rx) = mpsc::unbounded_channel();
            tx.send(LlmEvent::ContentDelta { delta: "ok".into() })
                .unwrap();
            tx.send(LlmEvent::Done {
                finish_reason: "stop".into(),
            })
            .unwrap();
            Ok(rx)
        }

        fn model_limits(&self) -> ModelLimits {
            ModelLimits::testing(8192)
        }
    }

    let llm = Arc::new(RecordingCachePolicyLlm {
        requests: Mutex::new(Vec::new()),
    });
    let session = TestSessionBuilder::new(llm.clone())
        .working_dir(".")
        .turn_hooks(Arc::new(AppendingHook))
        .build()
        .await;

    session
        .submit("hello".into(), new_turn_id(), None)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .output
        .unwrap();

    let requests = llm.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let req = &requests[0];
    assert!(
        req.messages
            .last()
            .unwrap()
            .joined_display_text("\n")
            .contains("<memory_recall>ephemeral</memory_recall>")
    );
    assert_eq!(
        req.cache_policy,
        LlmCachePolicy::ConversationPrefix {
            durable_prefix_len: req.messages.len() - 1,
        },
        "ephemeral hook-appended messages must stay outside durable_prefix_len"
    );
}
