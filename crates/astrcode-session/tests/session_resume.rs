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
