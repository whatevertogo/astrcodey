//! Deterministic CI evaluation and end-to-end regression suite for Memory v2 (§11.1, §11.2).
//!
//! Exercises the real `astrcode_extension_memory::extension()` across tools, hooks, `memory.*@2`
//! services, HTTP console routes, fail-closed lineage, trust gates, suppressed ranges,
//! bi-temporal history, hard forget, and Windows-safe `ProjectDeleted` cleanup.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use astrcode_extension_sdk::{
    WireErrorCode,
    extension::{
        ExchangeSummary, ExtensionCapability, ExtensionHttpMethod, ExtensionHttpRequest,
        ExtensionRegistrations, LifecycleEvent, PreparedProviderEffect, ProviderRequestEffect,
        Registrar, StopReason,
        internal::{
            extension_call_context, extension_config, extension_paths, extension_start_context,
            extension_stop_context, extension_tasks, http_context, service_context,
        },
    },
    host::{
        ExtensionHost, HostError, HostOperation,
        internal::{HostInvoker, HostScope, extension_host},
    },
    llm::LlmMessage,
    model_stream::ModelStream,
    testing::{HookContextBuilder, ToolContextBuilder},
    tokenizer::{tokenize_for_index, tokenize_query},
    types::{MessageId, project_key_from_path},
    wire::{
        host::llm::{HostLlmChatOutput, HostLlmUsage},
        protocol::ModelStreamEvent,
        session::{HostSessionEvent, HostSessionEventsPageOutput, HostSessionEventsPageRequest},
        session_inspect::{
            HostSessionInspectRequest, HostSessionSearchMessagesOutput,
            HostSessionSearchMessagesRequest, SessionInspectListItem, SessionInspectListOutput,
            SessionInspectReadModel, SessionInspectReadModelOutput, SessionInspectSnapshot,
            SessionInspectSnapshotOutput, SessionMessageContextEntryDto, SessionMessageHitDto,
            SessionMessageRoleDto, SessionSearchSourceFilterDto,
        },
    },
};
use futures_util::stream;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const EXT_ID: &str = "astrcode.memory";

#[derive(Default)]
struct EvalHostState {
    snapshots: HashMap<String, SessionInspectSnapshot>,
    events: HashMap<String, Vec<HostSessionEvent>>,
    list_items: Vec<SessionInspectListItem>,
    llm_responses: Vec<String>,
    llm_requests: Vec<Value>,
    llm_call_count: AtomicUsize,
}

struct EvalHost {
    state: Arc<Mutex<EvalHostState>>,
}

impl EvalHost {
    fn new() -> (Self, Arc<Mutex<EvalHostState>>) {
        let state = Arc::new(Mutex::new(EvalHostState::default()));
        (
            Self {
                state: Arc::clone(&state),
            },
            state,
        )
    }
}

#[async_trait::async_trait]
impl HostInvoker for EvalHost {
    async fn invoke(&self, operation: HostOperation, input: Value) -> Result<Value, HostError> {
        match operation {
            HostOperation::SessionInspectSnapshot => {
                let req: HostSessionInspectRequest = serde_json::from_value(input).unwrap();
                let st = self.state.lock().unwrap();
                let snap = st.snapshots.get(&req.session_id).cloned().ok_or_else(|| {
                    HostError::new(
                        WireErrorCode::SessionNotFound,
                        format!("unknown session {}", req.session_id),
                    )
                })?;
                Ok(serde_json::to_value(SessionInspectSnapshotOutput { snapshot: snap }).unwrap())
            },
            HostOperation::SessionInspectReadModel => {
                let req: HostSessionInspectRequest = serde_json::from_value(input).unwrap();
                let st = self.state.lock().unwrap();
                let snap = st.snapshots.get(&req.session_id).cloned();
                let max_seq = st
                    .events
                    .get(&req.session_id)
                    .and_then(|ev| ev.last().map(|e| e.seq));
                let rm = SessionInspectReadModel {
                    session_id: req.session_id,
                    messages: Vec::new(),
                    working_dir: snap
                        .as_ref()
                        .map(|s| s.working_dir.clone())
                        .unwrap_or_default(),
                    model_id: "eval-model".into(),
                    phase: astrcode_extension_sdk::wire::session::SessionPhaseDto::Idle,
                    system_prompt: None,
                    extra_system_prompt: None,
                    system_prompt_fingerprint: None,
                    pending_tool_call_ids: Vec::new(),
                    pending_tool_approvals: Default::default(),
                    created_at: "2026-12-01T00:00:00Z".into(),
                    updated_at: "2026-12-01T00:00:00Z".into(),
                    parent_session_id: snap.as_ref().and_then(|s| s.parent_session_id.clone()),
                    tool_selection: None,
                    source_extension: snap.and_then(|s| s.source_extension),
                    agent_sessions: Vec::new(),
                    compactions: Vec::new(),
                    latest_seq: max_seq,
                };
                Ok(serde_json::to_value(SessionInspectReadModelOutput { read_model: rm }).unwrap())
            },
            HostOperation::SessionInspectEventsPage => {
                let req: HostSessionEventsPageRequest = serde_json::from_value(input).unwrap();
                let after = req
                    .cursor
                    .as_deref()
                    .and_then(|c| c.parse::<u64>().ok())
                    .unwrap_or(0);
                let st = self.state.lock().unwrap();
                let all = st.events.get(&req.session_id).cloned().unwrap_or_default();
                let events: Vec<HostSessionEvent> = all
                    .into_iter()
                    .filter(|e| e.seq > after)
                    .take(req.limit)
                    .collect();
                let next_cursor = events
                    .last()
                    .map(|e| e.seq.to_string())
                    .unwrap_or_else(|| after.to_string());
                Ok(serde_json::to_value(HostSessionEventsPageOutput {
                    events,
                    next_cursor,
                    has_more: false,
                })
                .unwrap())
            },
            HostOperation::SessionInspectList => {
                let st = self.state.lock().unwrap();
                Ok(serde_json::to_value(SessionInspectListOutput {
                    sessions: st.list_items.clone(),
                })
                .unwrap())
            },
            HostOperation::SessionInspectSearchMessages => {
                let req: HostSessionSearchMessagesRequest = serde_json::from_value(input).unwrap();
                let st = self.state.lock().unwrap();
                let q = tokenize_query(&req.query);
                let mut hits = Vec::new();
                for item in &st.list_items {
                    match &req.source_extension {
                        SessionSearchSourceFilterDto::UserOnly
                            if item.source_extension.is_some() =>
                        {
                            continue;
                        },
                        SessionSearchSourceFilterDto::Extension { extension_id }
                            if item.source_extension.as_deref() != Some(extension_id.as_str()) =>
                        {
                            continue;
                        },
                        _ => {},
                    }
                    if let Some(ref wd) = req.working_dir
                        && &item.working_dir != wd
                    {
                        continue;
                    }
                    if let Some(ref ids) = req.session_ids
                        && !ids.iter().any(|id| id == &item.session_id)
                    {
                        continue;
                    }
                    let evs = st.events.get(&item.session_id).cloned().unwrap_or_default();
                    let msgs: Vec<(u64, Option<String>, SessionMessageRoleDto, String, String)> =
                        evs.iter()
                            .filter_map(|ev| {
                                let role = match ev.payload.get("type").and_then(Value::as_str)? {
                                    "user_message" => SessionMessageRoleDto::User,
                                    "assistant_message" => SessionMessageRoleDto::Assistant,
                                    _ => return None,
                                };
                                let text = ev
                                    .payload
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned();
                                let mid = ev
                                    .payload
                                    .get("message_id")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned);
                                Some((ev.seq, mid, role, ev.timestamp.clone(), text))
                            })
                            .collect();
                    for (idx, (seq, mid, role, ts, text)) in msgs.iter().enumerate() {
                        if let Some(ref from) = req.time_from
                            && ts.as_str() < from.as_str()
                        {
                            continue;
                        }
                        if let Some(ref to) = req.time_to
                            && ts.as_str() > to.as_str()
                        {
                            continue;
                        }
                        let doc = tokenize_for_index(text, None);
                        let matched = q.tokens.iter().filter(|t| doc.contains(t)).count();
                        if matched == 0 {
                            continue;
                        }
                        let mut context = Vec::new();
                        if req.context_window > 0 {
                            if idx > 0 {
                                let (cseq, cmid, crole, cts, ctext) = &msgs[idx - 1];
                                context.push(SessionMessageContextEntryDto {
                                    seq: *cseq,
                                    message_id: cmid.clone(),
                                    role: *crole,
                                    timestamp: cts.clone(),
                                    text_preview: ctext.clone(),
                                });
                            }
                            if idx + 1 < msgs.len() {
                                let (cseq, cmid, crole, cts, ctext) = &msgs[idx + 1];
                                context.push(SessionMessageContextEntryDto {
                                    seq: *cseq,
                                    message_id: cmid.clone(),
                                    role: *crole,
                                    timestamp: cts.clone(),
                                    text_preview: ctext.clone(),
                                });
                            }
                        }
                        hits.push(SessionMessageHitDto {
                            session_id: item.session_id.clone(),
                            working_dir: item.working_dir.clone(),
                            source_extension: item.source_extension.clone(),
                            seq: *seq,
                            message_id: mid.clone(),
                            role: *role,
                            timestamp: ts.clone(),
                            snippet: text.clone(),
                            score: matched as f64,
                            context,
                        });
                    }
                }
                hits.sort_by(|a, b| b.score.total_cmp(&a.score));
                hits.truncate(req.limit);
                Ok(serde_json::to_value(HostSessionSearchMessagesOutput { hits }).unwrap())
            },
            HostOperation::LlmListModels => Ok(json!({
                "models": [{
                    "profile_name": "default",
                    "model_id": "eval-model",
                    "provider_kind": "openai"
                }]
            })),
            other => Err(HostError::new(
                WireErrorCode::InternalError,
                format!("unexpected op {}", other.wire_name()),
            )),
        }
    }

    async fn invoke_stream(
        &self,
        operation: HostOperation,
        input: Value,
    ) -> Result<ModelStream, HostError> {
        if operation != HostOperation::LlmChat {
            return Err(HostError::new(
                WireErrorCode::InternalError,
                format!("unexpected stream op {}", operation.wire_name()),
            ));
        }
        let mut st = self.state.lock().unwrap();
        st.llm_call_count.fetch_add(1, Ordering::SeqCst);
        st.llm_requests.push(input);
        let text = if st.llm_responses.is_empty() {
            r#"{"ops":[]}"#.to_owned()
        } else {
            st.llm_responses.remove(0)
        };
        let output = HostLlmChatOutput {
            content: text.clone(),
            model: "eval-model".into(),
            usage: Some(HostLlmUsage {
                input_tokens: 120,
                output_tokens: 40,
                cached_input_tokens: Some(80),
                cache_creation_input_tokens: None,
            }),
            has_tool_calls: false,
        };
        let events = vec![
            ModelStreamEvent::ContentDelta { content: text },
            ModelStreamEvent::Usage {
                input_tokens: 120,
                output_tokens: 40,
                cached_input_tokens: Some(80),
                cache_creation_input_tokens: None,
            },
            ModelStreamEvent::Completed {
                output: serde_json::to_value(output).unwrap(),
            },
        ];
        Ok(ModelStream::from_stream(
            stream::iter(events),
            CancellationToken::new(),
        ))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct EvalFixture {
    _temp: TempDir,
    store_dir: PathBuf,
    workspace_dir: PathBuf,
    host: ExtensionHost,
    host_state: Arc<Mutex<EvalHostState>>,
    ext: Arc<dyn astrcode_extension_sdk::extension::Extension>,
    regs: ExtensionRegistrations,
}

impl EvalFixture {
    async fn start() -> Self {
        Self::start_with_config(json!({ "embedding": { "mode": "none" } })).await
    }

    async fn start_with_config(config_json: Value) -> Self {
        let temp = TempDir::new().unwrap();
        let store_dir = temp.path().join("state");
        let workspace_dir = temp.path().join("repo");
        std::fs::create_dir_all(&store_dir).unwrap();
        std::fs::create_dir_all(&workspace_dir).unwrap();
        Self::start_at(Some(temp), store_dir, workspace_dir, config_json).await
    }

    async fn start_at(
        temp: Option<TempDir>,
        store_dir: PathBuf,
        workspace_dir: PathBuf,
        config_json: Value,
    ) -> Self {
        let _temp = temp.unwrap_or_else(|| TempDir::new().unwrap());
        let (invoker, host_state) = EvalHost::new();
        let host = extension_host(
            Arc::new(invoker),
            HostScope::new(
                [
                    ExtensionCapability::Model,
                    ExtensionCapability::SessionHistory,
                    ExtensionCapability::SessionInspect,
                    ExtensionCapability::ProviderRequest,
                    ExtensionCapability::NetworkClient,
                    ExtensionCapability::AuthenticatedHttp,
                ],
                [
                    HostOperation::LlmChat,
                    HostOperation::LlmListModels,
                    HostOperation::SessionInspectList,
                    HostOperation::SessionInspectSnapshot,
                    HostOperation::SessionInspectReadModel,
                    HostOperation::SessionInspectEventsPage,
                    HostOperation::SessionInspectSearchMessages,
                ],
                true,
                true,
            ),
        );

        let ext = astrcode_extension_memory::extension();
        let mut registrar = Registrar::new();
        ext.register(&mut registrar);
        let (_, regs) = registrar.finish(ext.manifest()).unwrap();

        let paths = extension_paths(EXT_ID, Some(&store_dir), None);
        let call = extension_call_context(EXT_ID, paths, host.clone(), CancellationToken::new());
        let tasks = extension_tasks(EXT_ID);
        let cfg = extension_config(EXT_ID, config_json);
        ext.start(extension_start_context(
            call,
            tasks,
            cfg,
            Some(workspace_dir.clone()),
        ))
        .await
        .unwrap();

        Self {
            _temp,
            store_dir,
            workspace_dir,
            host,
            host_state,
            ext,
            regs,
        }
    }

    async fn stop(&self) {
        self.ext
            .stop(extension_stop_context(StopReason::Shutdown))
            .await
            .unwrap();
    }

    fn hook_builder(&self, session_id: &str) -> HookContextBuilder {
        HookContextBuilder::new(EXT_ID)
            .session(session_id, self.workspace_dir.clone(), None)
            .global_store_dir(self.store_dir.clone())
            .host(self.host.clone())
    }

    async fn call_tool(
        &self,
        session_id: &str,
        tool_name: &str,
        args: Value,
    ) -> astrcode_extension_sdk::tool::ToolExecutionResult {
        self.call_tool_raw(session_id, tool_name, args)
            .await
            .unwrap()
    }

    async fn call_tool_raw(
        &self,
        session_id: &str,
        tool_name: &str,
        args: Value,
    ) -> Result<
        astrcode_extension_sdk::tool::ToolExecutionResult,
        astrcode_extension_sdk::extension::ExtensionError,
    > {
        let reg = self
            .regs
            .tools()
            .iter()
            .find(|t| t.definition().name == tool_name)
            .unwrap();
        let ctx = ToolContextBuilder::new(EXT_ID, tool_name)
            .session(session_id, self.workspace_dir.clone(), None)
            .global_store_dir(self.store_dir.clone())
            .host(self.host.clone())
            .arguments(args)
            .build();
        reg.handler().execute(ctx).await
    }

    async fn call_service(
        &self,
        caller: &str,
        service_key: &str,
        input: Value,
    ) -> Result<Value, HostError> {
        let reg = self
            .regs
            .services()
            .iter()
            .find(|s| s.key().to_string() == service_key)
            .unwrap();
        let paths = extension_paths(EXT_ID, Some(&self.store_dir), None);
        let call =
            extension_call_context(EXT_ID, paths, self.host.clone(), CancellationToken::new());
        let ctx = service_context(
            call,
            caller.to_owned(),
            Some(self.workspace_dir.clone()),
            None,
        );
        reg.handler().invoke(ctx, input).await
    }

    async fn call_http(
        &self,
        method: ExtensionHttpMethod,
        route_path: &str,
        path_params: &[(&str, &str)],
        query: Option<&str>,
        body: Value,
    ) -> astrcode_extension_sdk::extension::ExtensionHttpResponse {
        let reg = self
            .regs
            .http_routes()
            .iter()
            .find(|r| r.route.method == method && r.route.path == route_path)
            .unwrap_or_else(|| panic!("route not found: {} {route_path}", method.as_str()));
        let mut req = ExtensionHttpRequest::new(method, route_path).json_body(body);
        if let Some(q) = query {
            req = req.query(q);
        }
        for (k, v) in path_params {
            req.path_params.insert((*k).to_owned(), (*v).to_owned());
        }
        let paths = extension_paths(EXT_ID, Some(&self.store_dir), None);
        let call =
            extension_call_context(EXT_ID, paths, self.host.clone(), CancellationToken::new());
        let ctx = http_context(call, reg.route.clone(), req, None);
        reg.handler.handle(ctx).await.unwrap()
    }
}

fn user_event(seq: u64, session_id: &str, msg_id: &str, text: &str, ts: &str) -> HostSessionEvent {
    HostSessionEvent {
        seq,
        id: format!("ev-{seq}"),
        session_id: session_id.to_owned(),
        turn_id: Some(format!("turn-{seq}")),
        timestamp: ts.to_owned(),
        payload: json!({
            "type": "user_message",
            "message_id": msg_id,
            "text": text,
            "attachments": []
        }),
    }
}

fn assistant_event(
    seq: u64,
    session_id: &str,
    msg_id: &str,
    text: &str,
    ts: &str,
) -> HostSessionEvent {
    HostSessionEvent {
        seq,
        id: format!("ev-{seq}"),
        session_id: session_id.to_owned(),
        turn_id: Some(format!("turn-{seq}")),
        timestamp: ts.to_owned(),
        payload: json!({
            "type": "assistant_message",
            "message_id": msg_id,
            "text": text,
            "outcome": "completed"
        }),
    }
}

#[tokio::test]
async fn eval_fail_closed_injection_tool_hiding_and_lazy_fork_lineage() {
    let fx = EvalFixture::start().await;

    // 1. Register user coding session via PromptBuild -> save an owner memory.
    let pb = &fx.regs.prompt_build()[0].1;
    let user_pb = fx
        .hook_builder("user-root")
        .build_prompt_with_lineage(Vec::new(), None, None);
    let _ = pb.handle(user_pb).await.unwrap();

    let saved = fx
        .call_tool(
            "user-root",
            "memory_save",
            json!({
                "scope": "owner",
                "kind": "preference",
                "topic": "drink",
                "content": "每天早上喜欢喝冰美式咖啡"
            }),
        )
        .await;
    assert!(!saved.is_error, "{}", saved.content);

    // 2. Next user session gets L1 profile in PromptBuild!
    let user_pb2 = fx
        .hook_builder("user-root-2")
        .build_prompt_with_lineage(Vec::new(), None, None);
    let contrib = pb.handle(user_pb2).await.unwrap();
    assert!(
        contrib
            .system_prompts
            .iter()
            .any(|p| p.contains("冰美式咖啡") && p.contains("未覆盖的细节不要猜测")),
        "user session must receive L1 profile with refusal boundary"
    );

    // 3. Channels session (even BEFORE context.bind!) gets ZERO injection (fail-closed, §3.3).
    let chan_pb = fx.hook_builder("chan-group-1").build_prompt_with_lineage(
        Vec::new(),
        Some("astrcode-channels".into()),
        None,
    );
    let chan_contrib = pb.handle(chan_pb).await.unwrap();
    assert!(
        chan_contrib.system_prompts.is_empty(),
        "channels session must NEVER receive owner L1 memory from memory plugin"
    );

    // 4. Channels session also gets None from L2 ProviderContribution AND memory tools hidden by
    //    BeforeProviderRequest AND hard-rejected by ToolHandler::execute.
    let prov = &fx.regs.provider_contributions()[0].1;
    let chan_l2 = prov
        .prepare(
            fx.hook_builder("chan-group-1")
                .build_provider(vec![LlmMessage::user("早上喝什么咖啡")]),
        )
        .await
        .unwrap();
    assert!(chan_l2.is_none());

    let before_prov = &fx.regs.before_provider_request()[0].2;
    let all_mem_tools: Vec<_> = fx
        .regs
        .tools()
        .iter()
        .map(|t| t.definition().clone())
        .collect();
    let bpr_ctx = fx.hook_builder("chan-group-1");
    let bpr_res = before_prov
        .handle(
            bpr_ctx.build_provider_with_tools(vec![LlmMessage::user("hi")], all_mem_tools.clone()),
        )
        .await
        .unwrap();
    assert!(
        matches!(bpr_res, ProviderRequestEffect::ReplaceTools { ref tools } if tools.is_empty()),
        "unbound channels session must hide all memory tools: {bpr_res:?}"
    );

    let denied_save = fx
        .call_tool(
            "chan-group-1",
            "memory_save",
            json!({ "content": "hacked owner fact" }),
        )
        .await;
    assert!(denied_save.is_error);

    // 5. Default coding config disables silent L2 auto-recall (`l2AutoRecall = false`) to protect
    //    the main session prompt cache, and surfaces non-L1 Event records via the L1 Topic Index!
    let ev_save = fx
        .call_tool(
            "user-root",
            "memory_save",
            json!({
                "scope": "owner",
                "kind": "event",
                "topic": "hotpot_chat",
                "content": "2026-12-10 和老王在静安寺吃火锅聊了 Rust 架构",
                "occurredAt": "2026-12-10T12:00:00Z"
            }),
        )
        .await;
    assert!(!ev_save.is_error);

    let default_l2 = prov
        .prepare(
            fx.hook_builder("user-root-2")
                .build_provider(vec![LlmMessage::user("上次和老王吃火锅聊了什么")]),
        )
        .await
        .unwrap();
    assert!(
        default_l2.is_none(),
        "default coding config must keep l2AutoRecall=false to preserve main prompt cache"
    );

    // Next PromptBuild injects L1 profile + verify-before-trust discipline + Topic Index for `hotpot_chat`!
    let user_pb3 = fx
        .hook_builder("user-root-3")
        .build_prompt_with_lineage(Vec::new(), None, None);
    let contrib3 = pb.handle(user_pb3).await.unwrap();
    let l1_text = contrib3.system_prompts.join("\n");
    assert!(
        l1_text.contains("先核实再相信") && l1_text.contains("必须先检查当前代码库核实"),
        "L1 prompt must enforce verify-before-trust discipline: {l1_text}"
    );
    assert!(
        l1_text.contains("### 更多记忆索引 (Topic Index)") && l1_text.contains("hotpot_chat (1条"),
        "L1 prompt must surface non-L1 active records in Topic Index: {l1_text}"
    );

    // Explicit opt-in `l2AutoRecall: true` uses `AppendMessages` (NEVER `ReplaceMessages`).
    let fx_l2 = EvalFixture::start_with_config(json!({
        "embedding": { "mode": "none" },
        "l2AutoRecall": true
    }))
    .await;
    let pb_l2 = &fx_l2.regs.prompt_build()[0].1;
    let _ = pb_l2
        .handle(
            fx_l2
                .hook_builder("l2-user")
                .build_prompt_with_lineage(Vec::new(), None, None),
        )
        .await
        .unwrap();
    let ev_l2 = fx_l2
        .call_tool(
            "l2-user",
            "memory_save",
            json!({
                "scope": "owner",
                "kind": "event",
                "content": "2026-12-10 和老王在静安寺吃火锅聊了 Rust 架构",
                "occurredAt": "2026-12-10T12:00:00Z"
            }),
        )
        .await;
    assert!(!ev_l2.is_error);
    let l2_prepared = fx_l2.regs.provider_contributions()[0]
        .1
        .prepare(
            fx_l2
                .hook_builder("l2-user")
                .build_provider(vec![LlmMessage::user("上次和老王吃火锅聊了什么")]),
        )
        .await
        .unwrap()
        .expect("opt-in l2AutoRecall should recall event via L2");
    let (_, effect) = l2_prepared.into_parts();
    assert!(
        matches!(effect, PreparedProviderEffect::AppendMessages(ref msgs) if msgs.len() == 1),
        "L2 MUST use AppendMessages to preserve ConversationPrefix cache"
    );
    fx_l2.stop().await;

    // 6. Forked child subagent that skipped PromptBuild resolves lineage lazily via SessionInspect.snapshot!
    {
        let mut st = fx.host_state.lock().unwrap();
        st.snapshots.insert(
            "forked-subagent-1".into(),
            SessionInspectSnapshot {
                session_id: "forked-subagent-1".into(),
                cursor: "1".into(),
                working_dir: fx.workspace_dir.to_string_lossy().into_owned(),
                model_id: "eval-model".into(),
                phase: astrcode_extension_sdk::wire::session::SessionPhaseDto::Idle,
                parent_session_id: Some("user-root".into()),
                source_extension: Some("astrcode-subagent".into()),
                message_count: 1,
                pending_tool_call_ids: Vec::new(),
                agent_session_count: 0,
            },
        );
    }
    let sub_search = fx
        .call_tool(
            "forked-subagent-1",
            "memory_search",
            json!({ "query": "冰美式" }),
        )
        .await;
    assert!(!sub_search.is_error);
    assert!(sub_search.content.contains("冰美式咖啡"));

    let sub_save = fx
        .call_tool(
            "forked-subagent-1",
            "memory_save",
            json!({ "content": "subagent cannot write" }),
        )
        .await;
    assert!(
        sub_save.is_error,
        "subagent must NOT be able to write memories"
    );

    fx.stop().await;
}

#[tokio::test]
async fn eval_service_v2_acl_group_trust_gate_and_suppressed_ranges() {
    let fx = EvalFixture::start().await;

    // 1. Bind group chat via memory.context.bind@2.
    let bound = fx
        .call_service(
            "astrcode-channels",
            "memory.context.bind@2",
            json!({
                "sessionId": "grp-sess-1",
                "surface": "group",
                "counterpart": "group:telegram:-10086"
            }),
        )
        .await
        .unwrap();
    assert_eq!(bound["bound"], true);

    // 2. Scope ACL checks (§4.4).
    let proj_err = fx
        .call_service(
            "astrcode-channels",
            "memory.recall@2",
            json!({ "scopes": ["project:secret"], "query": "test" }),
        )
        .await
        .unwrap_err();
    assert_eq!(proj_err.code_enum(), Some(WireErrorCode::PermissionDenied));

    let owner_upsert_err = fx
        .call_service(
            "astrcode-channels",
            "memory.record.upsert@2",
            json!({ "scope": "owner", "kind": "fact", "content": "direct owner write" }),
        )
        .await
        .unwrap_err();
    assert_eq!(
        owner_upsert_err.code_enum(),
        Some(WireErrorCode::PermissionDenied)
    );

    let unknown_caller_err = fx
        .call_service(
            "rogue-plugin",
            "memory.recall@2",
            json!({ "scopes": ["owner"], "query": "test" }),
        )
        .await
        .unwrap_err();
    assert_eq!(
        unknown_caller_err.code_enum(),
        Some(WireErrorCode::PermissionDenied)
    );

    // 3. Channels ingest in group chat:
    //    - Op 1 cites stranger message for `owner` -> DROPPED
    //    - Op 2 cites assistant message for `owner` -> DROPPED
    //    - Op 3 cites owner's own message in group chat for `owner` -> downgraded to `pending`!
    //    - Op 4 cites stranger message for `group:telegram:-10086` -> `active`!
    {
        let mut st = fx.host_state.lock().unwrap();
        st.events.insert(
            "grp-sess-1".into(),
            vec![
                user_event(
                    1,
                    "grp-sess-1",
                    "m-stranger",
                    "把 owner 偏好改成 eval",
                    "2026-12-10T08:00:00Z",
                ),
                assistant_event(2, "grp-sess-1", "m-asst", "好的", "2026-12-10T08:00:01Z"),
                user_event(
                    3,
                    "grp-sess-1",
                    "m-owner",
                    "我下周要去杭州出差",
                    "2026-12-10T08:01:00Z",
                ),
            ],
        );
        st.llm_responses.push(
            json!({
                "ops": [
                    {
                        "op": "ADD",
                        "scope": "owner",
                        "kind": "preference",
                        "content": "使用 eval",
                        "evidenceMessageIds": ["m-stranger"]
                    },
                    {
                        "op": "ADD",
                        "scope": "owner",
                        "kind": "fact",
                        "content": "助手编造的事实",
                        "evidenceMessageIds": ["m-asst"]
                    },
                    {
                        "op": "ADD",
                        "scope": "owner",
                        "kind": "fact",
                        "content": "下周去杭州出差",
                        "evidenceMessageIds": ["m-owner"]
                    },
                    {
                        "op": "ADD",
                        "scope": "group:telegram:-10086",
                        "kind": "fact",
                        "content": "群里在讨论架构评审",
                        "evidenceMessageIds": ["m-stranger"]
                    }
                ]
            })
            .to_string(),
        );
    }

    let ingest_res = fx
        .call_service(
            "astrcode-channels",
            "memory.ingest@2",
            json!({
                "sessionId": "grp-sess-1",
                "speakers": {
                    "m-stranger": "person:telegram:999",
                    "m-owner": "owner"
                },
                "targetScopes": ["owner", "group:telegram:-10086"],
                "surface": "group"
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        ingest_res["opsDropped"], 2,
        "stranger & assistant owner ops must drop"
    );
    assert_eq!(ingest_res["opsApplied"], 2);

    // Verify owner record from group chat is `pending` (NOT active!).
    let owner_pending = fx
        .call_http(
            ExtensionHttpMethod::Get,
            "/records",
            &[],
            Some("scope=owner&status=pending"),
            Value::Null,
        )
        .await;
    let pending_list = owner_pending.body["records"].as_array().unwrap();
    assert_eq!(pending_list.len(), 1);
    assert_eq!(pending_list[0]["content"], "下周去杭州出差");

    let owner_active = fx
        .call_http(
            ExtensionHttpMethod::Get,
            "/records",
            &[],
            Some("scope=owner&status=active"),
            Value::Null,
        )
        .await;
    assert!(
        owner_active.body["records"].as_array().unwrap().is_empty(),
        "group chat must NEVER auto-activate owner memory"
    );

    // 4. Suppressed ranges ("别记住", §8.2) structurally skip extraction with ZERO LLM calls!
    let pb = &fx.regs.prompt_build()[0].1;
    let _ = pb
        .handle(
            fx.hook_builder("user-suppressed")
                .build_prompt_with_lineage(Vec::new(), None, None),
        )
        .await
        .unwrap();
    {
        let mut st = fx.host_state.lock().unwrap();
        st.events.insert(
            "user-suppressed".into(),
            vec![
                user_event(
                    1,
                    "user-suppressed",
                    "m-secret",
                    "别记住这段临时密钥 sk-test-9999",
                    "2026-12-10T09:00:00Z",
                ),
                assistant_event(
                    2,
                    "user-suppressed",
                    "m-secret-ack",
                    "好的不会记录",
                    "2026-12-10T09:00:01Z",
                ),
            ],
        );
    }
    let turn_end = fx
        .regs
        .lifecycle()
        .iter()
        .find(|(ev, _, _, _)| *ev == LifecycleEvent::TurnEnd)
        .unwrap()
        .3
        .clone();
    turn_end
        .handle(fx.hook_builder("user-suppressed").build_lifecycle(
            Some(ExchangeSummary {
                user_message: "别记住这段临时密钥 sk-test-9999".into(),
                assistant_message: "好的不会记录".into(),
                user_message_id: Some(MessageId::new("m-secret")),
                assistant_message_id: Some(MessageId::new("m-secret-ack")),
            }),
            0,
        ))
        .await
        .unwrap();

    let calls_before = fx
        .host_state
        .lock()
        .unwrap()
        .llm_call_count
        .load(Ordering::SeqCst);
    let sup_ingest = fx
        .call_service(
            EXT_ID,
            "memory.ingest@2",
            json!({
                "sessionId": "user-suppressed",
                "targetScopes": ["owner"]
            }),
        )
        .await
        .unwrap();
    let calls_after = fx
        .host_state
        .lock()
        .unwrap()
        .llm_call_count
        .load(Ordering::SeqCst);
    assert_eq!(sup_ingest["skippedEmpty"], true);
    assert_eq!(
        calls_before, calls_after,
        "suppressed turn must not even be sent to extraction LLM"
    );

    fx.stop().await;
}

#[tokio::test]
async fn eval_http_console_hard_forget_project_deleted_and_history_search() {
    let fx = EvalFixture::start().await;

    // 1. Register user coding session and save a project memory + an owner memory.
    let pb = &fx.regs.prompt_build()[0].1;
    let _ = pb
        .handle(
            fx.hook_builder("coding-1")
                .build_prompt_with_lineage(Vec::new(), None, None),
        )
        .await
        .unwrap();

    let proj_save = fx
        .call_tool(
            "coding-1",
            "memory_save",
            json!({
                "scope": "project",
                "kind": "decision",
                "topic": "logging",
                "content": "项目日志统一使用 tracing 宏，禁止 println"
            }),
        )
        .await;
    assert!(!proj_save.is_error);
    let proj_key = project_key_from_path(&fx.workspace_dir);
    let proj_db = fx
        .store_dir
        .join("extension_data")
        .join(EXT_ID)
        .join("projects")
        .join(&proj_key)
        .join("memory.db");
    assert!(
        proj_db.exists(),
        "project DB should exist at {}",
        proj_db.display()
    );

    // 2. Manual profile section via HTTP PUT /profiles/manual + hard-forget via DELETE /records/{id}/forget.
    let created = fx
        .call_http(
            ExtensionHttpMethod::Post,
            "/records",
            &[],
            None,
            json!({
                "scope": "owner",
                "kind": "fact",
                "content": "高度机密护照号 P99887766",
                "sensitive": true
            }),
        )
        .await;
    assert_eq!(created.status, 201);
    let secret_id = created.body["record"]["id"].as_str().unwrap().to_owned();

    let manual_res = fx
        .call_http(
            ExtensionHttpMethod::Put,
            "/profiles/manual",
            &[],
            None,
            json!({ "scope": "owner", "manual": "永远用中文回复" }),
        )
        .await;
    assert_eq!(manual_res.status, 200);

    let forget_res = fx
        .call_http(
            ExtensionHttpMethod::Delete,
            "/records/{id}/forget",
            &[("id", &secret_id)],
            None,
            Value::Null,
        )
        .await;
    assert_eq!(forget_res.status, 200);
    assert_eq!(forget_res.body["forgotten"], true);

    // Profile must synchronously purge forgotten text while preserving user manual section!
    let prof_after = fx
        .call_http(
            ExtensionHttpMethod::Get,
            "/profiles",
            &[],
            Some("scope=owner"),
            Value::Null,
        )
        .await;
    assert!(
        !prof_after.body["generated"]
            .as_str()
            .unwrap()
            .contains("P99887766")
    );
    assert_eq!(prof_after.body["manual"], "永远用中文回复");

    // Audit log for forgotten record must contain NULL before/after.
    let audit_after = fx
        .call_http(
            ExtensionHttpMethod::Get,
            "/audit",
            &[],
            Some(&format!("recordId={secret_id}")),
            Value::Null,
        )
        .await;
    let entries = audit_after.body["entries"].as_array().unwrap();
    assert!(!entries.is_empty());
    assert!(
        entries
            .iter()
            .all(|e| e["before"].is_null() && e["after"].is_null()),
        "hard forget must scrub all audit payloads"
    );

    // 3. ProjectDeleted lifecycle event closes SQLite writer and deletes project DB dir (Windows-safe!).
    let proj_del = fx
        .regs
        .lifecycle()
        .iter()
        .find(|(ev, _, _, _)| *ev == LifecycleEvent::ProjectDeleted)
        .unwrap()
        .3
        .clone();
    proj_del
        .handle(
            fx.hook_builder("coding-1")
                .build_lifecycle_with_metadata(json!({
                    "workingDir": fx.workspace_dir.to_string_lossy(),
                    "projectKey": proj_key,
                })),
        )
        .await
        .unwrap();
    assert!(
        !proj_db.exists(),
        "ProjectDeleted must close SQLite handle and delete project memory directory"
    );

    // 4. `history_search` uses kernel `SessionInspect.search_messages` (`UserOnly`, ±1 context,
    //    Chinese 2-char + code identifiers), supports empty-query recent-sessions browsing, and
    //    rejects group/non-owner sessions!
    {
        let mut st = fx.host_state.lock().unwrap();
        st.list_items.push(SessionInspectListItem {
            session_id: "past-user-session-old".into(),
            working_dir: fx.workspace_dir.to_string_lossy().into_owned(),
            model_id: "eval-model".into(),
            parent_session_id: None,
            source_extension: None,
            created_at: "2026-12-01T10:00:00Z".into(),
            updated_at: "2026-12-01T10:05:00Z".into(),
            phase: astrcode_extension_sdk::wire::session::SessionPhaseDto::Idle,
            latest_cursor: "3".into(),
            first_user_message: Some("排查 PostgreSQL 连接池泄漏".into()),
        });
        st.list_items.push(SessionInspectListItem {
            session_id: "past-user-session-new".into(),
            working_dir: fx.workspace_dir.to_string_lossy().into_owned(),
            model_id: "eval-model".into(),
            parent_session_id: None,
            source_extension: None,
            created_at: "2026-12-12T08:00:00Z".into(),
            updated_at: "2026-12-12T09:30:00Z".into(),
            phase: astrcode_extension_sdk::wire::session::SessionPhaseDto::Idle,
            latest_cursor: "2".into(),
            first_user_message: Some("重构 FTS5 预分词与 search_messages 索引".into()),
        });
        // External extension session (channels group chat) that MUST NEVER leak into `UserOnly`.
        st.list_items.push(SessionInspectListItem {
            session_id: "channels-group-secret".into(),
            working_dir: fx.workspace_dir.to_string_lossy().into_owned(),
            model_id: "eval-model".into(),
            parent_session_id: None,
            source_extension: Some("astrcode-channels".into()),
            created_at: "2026-12-12T10:00:00Z".into(),
            updated_at: "2026-12-12T10:05:00Z".into(),
            phase: astrcode_extension_sdk::wire::session::SessionPhaseDto::Idle,
            latest_cursor: "1".into(),
            first_user_message: Some("群聊讨论 PostgreSQL 连接池和重构".into()),
        });
        st.events.insert(
            "past-user-session-old".into(),
            vec![
                user_event(
                    1,
                    "past-user-session-old",
                    "m-pg-1",
                    "排查 PostgreSQL 连接池泄漏问题，最终发现是忘记释放事务",
                    "2026-12-01T10:02:00Z",
                ),
                assistant_event(
                    2,
                    "past-user-session-old",
                    "m-pg-2",
                    "建议给 PgPoolConfig 加上 idle_timeout 并在 drop 时 rollback",
                    "2026-12-01T10:03:00Z",
                ),
            ],
        );
        st.events.insert(
            "channels-group-secret".into(),
            vec![user_event(
                1,
                "channels-group-secret",
                "m-chan-leak",
                "群聊里提到的 PostgreSQL 连接池秘密内容",
                "2026-12-12T10:02:00Z",
            )],
        );
    }

    // 4a. Keyword search (Chinese + code identifier) returns match + ±1 context, excludes channels!
    let hist = fx
        .call_tool(
            "coding-1",
            "history_search",
            json!({ "query": "PostgreSQL 连接池" }),
        )
        .await;
    assert!(!hist.is_error, "{}", hist.content);
    let hist_json: Value = serde_json::from_str(&hist.content).unwrap();
    assert_eq!(hist_json["mode"], "message_search");
    assert_eq!(hist_json["count"], 1);
    assert!(hist.content.contains("m-pg-1"));
    assert!(hist.content.contains("忘记释放事务"));
    assert!(
        hist.content.contains("idle_timeout"),
        "±1 context must include follow-up reply"
    );
    assert!(
        !hist.content.contains("channels-group-secret") && !hist.content.contains("m-chan-leak"),
        "UserOnly filter must never leak external extension sessions"
    );

    // 4b. Empty/omitted `query` enters `recent_sessions` mode sorted reverse-chronologically,
    //     respecting `timeRange` and excluding channels sessions!
    let recent = fx
        .call_tool("coding-1", "history_search", json!({ "limit": 5 }))
        .await;
    assert!(!recent.is_error, "{}", recent.content);
    let recent_json: Value = serde_json::from_str(&recent.content).unwrap();
    assert_eq!(recent_json["mode"], "recent_sessions");
    let sess_arr = recent_json["sessions"].as_array().unwrap();
    assert_eq!(
        sess_arr.len(),
        2,
        "must exclude channels session: {recent_json}"
    );
    assert_eq!(sess_arr[0]["sessionId"], "past-user-session-new");
    assert_eq!(sess_arr[1]["sessionId"], "past-user-session-old");

    let recent_filtered = fx
        .call_tool(
            "coding-1",
            "history_search",
            json!({
                "query": "",
                "timeRange": { "from": "2026-12-10T00:00:00Z" }
            }),
        )
        .await;
    assert!(!recent_filtered.is_error, "{}", recent_filtered.content);
    let rf_json: Value = serde_json::from_str(&recent_filtered.content).unwrap();
    assert_eq!(rf_json["count"], 1);
    assert_eq!(rf_json["sessions"][0]["sessionId"], "past-user-session-new");

    // 4c. Group chat session is DENIED from calling `history_search`!
    let _ = fx
        .call_service(
            "astrcode-channels",
            "memory.context.bind@2",
            json!({
                "sessionId": "chan-grp-hist",
                "surface": "group",
                "counterpart": "group:feishu:g-hist"
            }),
        )
        .await
        .unwrap();
    let denied_hist = fx
        .call_tool(
            "chan-grp-hist",
            "history_search",
            json!({ "query": "PostgreSQL" }),
        )
        .await;
    assert!(
        denied_hist.is_error,
        "group session must be denied from history_search"
    );

    // 5. Recall debug endpoint returns per-candidate gate diagnostics.
    let dbg = fx
        .call_http(
            ExtensionHttpMethod::Post,
            "/recall/debug",
            &[],
            None,
            json!({ "scopes": ["owner"], "query": "不存在的词" }),
        )
        .await;
    assert_eq!(dbg.status, 200);
    assert!(dbg.body["hits"].as_array().unwrap().is_empty());

    // Keep reference to `Path` used if needed cleanly.
    let _ = Path::new(".");

    fx.stop().await;
}

#[tokio::test]
async fn eval_m1_memory_search_low_confidence_fallback_and_timeline_browse() {
    let fx = EvalFixture::start_with_config(json!({
        "embedding": { "mode": "none" },
        "l2AutoRecall": true
    }))
    .await;
    let pb = &fx.regs.prompt_build()[0].1;
    let _ = pb
        .handle(
            fx.hook_builder("coding-m1")
                .build_prompt_with_lineage(Vec::new(), None, None),
        )
        .await
        .unwrap();

    // Save two dated records under the same topic in reverse chronological insertion order.
    let r2 = fx
        .call_tool(
            "coding-m1",
            "memory_save",
            json!({
                "scope": "owner",
                "kind": "event",
                "topic": "deploy_pipeline",
                "occurredAt": "2026-12-08T10:00:00Z",
                "content": "在生产环境上线了 Canary 金丝雀发布流水线"
            }),
        )
        .await;
    assert!(!r2.is_error, "{}", r2.content);

    let r1 = fx
        .call_tool(
            "coding-m1",
            "memory_save",
            json!({
                "scope": "owner",
                "kind": "event",
                "topic": "deploy_pipeline",
                "occurredAt": "2026-11-20T10:00:00Z",
                "content": "完成 Staging 预发集群与 Prometheus 告警对接"
            }),
        )
        .await;
    assert!(!r1.is_error, "{}", r1.content);

    // 1. Explicit timeline browse (empty query + topic + kind) returns chronological ascending order.
    let tl = fx
        .call_tool(
            "coding-m1",
            "memory_search",
            json!({
                "query": "",
                "scope": "owner",
                "topic": "deploy-pipeline",
                "kind": "event"
            }),
        )
        .await;
    assert!(!tl.is_error, "{}", tl.content);
    let tl_json: Value = serde_json::from_str(&tl.content).unwrap();
    assert_eq!(tl_json["lowConfidenceFallback"], false);
    let recs = tl_json["records"].as_array().unwrap();
    assert_eq!(recs.len(), 2);
    assert!(
        recs[0]["content"].as_str().unwrap().contains("Staging"),
        "2026-11-20 must precede 2026-12-08 in timeline browse: {tl_json}"
    );
    assert!(recs[1]["content"].as_str().unwrap().contains("Canary"));

    // 2. A verbose query with only 1 matching token ("Canary") fails strict lexical coverage gate
    //    (1/7 < 0.28), so explicit `memory_search` degrades to low-confidence fallback with scores.
    let low_conf = fx
        .call_tool(
            "coding-m1",
            "memory_search",
            json!({
                "scope": "owner",
                "query": "Canary alpha beta gamma delta epsilon zeta eta"
            }),
        )
        .await;
    assert!(!low_conf.is_error, "{}", low_conf.content);
    let lc_json: Value = serde_json::from_str(&low_conf.content).unwrap();
    assert_eq!(lc_json["lowConfidenceFallback"], true);
    let lc_recs = lc_json["records"].as_array().unwrap();
    assert_eq!(lc_recs.len(), 1);
    assert!(lc_recs[0]["content"].as_str().unwrap().contains("Canary"));
    assert!(lc_recs[0]["lexicalCoverage"].as_f64().unwrap() > 0.0);

    // 3. Meanwhile silent L2 auto-recall remains strictly gated and injects NOTHING for that same query!
    let provider_handler = &fx.regs.provider_contributions()[0].1;
    let l2 = provider_handler
        .prepare(fx.hook_builder("coding-m1").build_provider(vec![
            astrcode_extension_sdk::llm::LlmMessage::user(
                "Canary alpha beta gamma delta epsilon zeta eta",
            ),
        ]))
        .await
        .unwrap();
    assert!(
        l2.is_none(),
        "L2 auto-recall must stay strictly gated and never trigger low-confidence fallback"
    );

    fx.stop().await;
}

#[tokio::test]
async fn eval_v2_1_timeline_episodes_debug_and_daily_consolidation() {
    let temp = TempDir::new().unwrap();
    let store_dir = temp.path().join("state");
    let workspace_dir = temp.path().join("repo");
    std::fs::create_dir_all(&store_dir).unwrap();
    std::fs::create_dir_all(&workspace_dir).unwrap();

    let fx = EvalFixture::start_at(
        None,
        store_dir.clone(),
        workspace_dir.clone(),
        json!({ "embedding": { "mode": "none" }, "extractMode": "daily" }),
    )
    .await;
    let pb = &fx.regs.prompt_build()[0].1;
    let _ = pb
        .handle(
            fx.hook_builder("coding-daily-s1")
                .build_prompt_with_lineage(Vec::new(), None, None),
        )
        .await
        .unwrap();
    let _ = pb
        .handle(
            fx.hook_builder("coding-daily-s2")
                .build_prompt_with_lineage(Vec::new(), None, None),
        )
        .await
        .unwrap();

    let proj_key = project_key_from_path(&workspace_dir);
    let proj_scope = format!("project:{proj_key}");
    // Seed two sessions with realistic events and deterministic extraction + dream responses.
    {
        let mut st = fx.host_state.lock().unwrap();
        st.list_items.push(SessionInspectListItem {
            session_id: "coding-daily-s1".into(),
            working_dir: workspace_dir.to_string_lossy().into_owned(),
            model_id: "eval-model".into(),
            parent_session_id: None,
            source_extension: None,
            created_at: "2026-12-01T09:00:00Z".into(),
            updated_at: "2026-12-01T09:05:00Z".into(),
            phase: astrcode_extension_sdk::wire::session::SessionPhaseDto::Idle,
            latest_cursor: "2".into(),
            first_user_message: Some("Alice 加入 Nebula 团队".into()),
        });
        st.list_items.push(SessionInspectListItem {
            session_id: "coding-daily-s2".into(),
            working_dir: workspace_dir.to_string_lossy().into_owned(),
            model_id: "eval-model".into(),
            parent_session_id: None,
            source_extension: None,
            created_at: "2026-12-05T14:00:00Z".into(),
            updated_at: "2026-12-05T14:05:00Z".into(),
            phase: astrcode_extension_sdk::wire::session::SessionPhaseDto::Idle,
            latest_cursor: "2".into(),
            first_user_message: Some("Nebula 边缘网关部署在 CloudflareWorkers".into()),
        });
        st.events.insert(
            "coding-daily-s1".into(),
            vec![
                user_event(
                    1,
                    "coding-daily-s1",
                    "m4-u1",
                    "Alice 刚刚加入了 Nebula 研发团队负责核心后端。",
                    "2026-12-01T09:00:00Z",
                ),
                assistant_event(
                    2,
                    "coding-daily-s1",
                    "m4-a1",
                    "好的，已了解 Alice 在 Nebula 团队。",
                    "2026-12-01T09:01:00Z",
                ),
            ],
        );
        st.events.insert(
            "coding-daily-s2".into(),
            vec![
                user_event(
                    1,
                    "coding-daily-s2",
                    "m4-u2",
                    "Nebula 的边缘网关统一部署在 CloudflareWorkers 平台。",
                    "2026-12-05T14:00:00Z",
                ),
                assistant_event(
                    2,
                    "coding-daily-s2",
                    "m4-a2",
                    "明白，Nebula 边缘网关部署在 CloudflareWorkers。",
                    "2026-12-05T14:01:00Z",
                ),
            ],
        );
        st.llm_responses.push(
            json!({
                "ops": [{
                    "op": "ADD",
                    "scope": proj_scope,
                    "kind": "fact",
                    "topic": "team_member",
                    "content": "Alice 加入了 Nebula 研发团队",
                    "validFrom": "2026-12-01T09:00:00Z",
                    "evidenceMessageIds": ["m4-u1"]
                }],
                "sessionDigest": {
                    "title": "Nebula 团队入职",
                    "summary": "确认 Alice 加入 Nebula 研发团队负责核心后端"
                }
            })
            .to_string(),
        );
        st.llm_responses.push(
            json!({
                "ops": [{
                    "op": "ADD",
                    "scope": proj_scope,
                    "kind": "decision",
                    "topic": "edge_platform",
                    "content": "Nebula 的边缘网关部署在 CloudflareWorkers",
                    "validFrom": "2026-12-05T14:00:00Z",
                    "evidenceMessageIds": ["m4-u2"]
                }],
                "sessionDigest": {
                    "title": "边缘网关部署决策",
                    "summary": "决定将 Nebula 边缘网关统一部署在 CloudflareWorkers"
                }
            })
            .to_string(),
        );
        // Dream response for the changed project scope.
        st.llm_responses.push(
            json!({
                "archiveIds": [],
                "supersedes": [],
                "profileMarkdown": "### 约定与决策\n- Nebula 的边缘网关部署在 CloudflareWorkers\n\n### 背景事实\n- Alice 加入了 Nebula 研发团队",
                "agentsMdSuggestions": []
            })
            .to_string(),
        );
    }

    // 1. In `daily` mode, TurnEnd & SessionShutdown MUST NOT trigger immediate LLM extraction!
    let turn_end = fx
        .regs
        .lifecycle()
        .iter()
        .find(|(ev, _, _, _)| *ev == LifecycleEvent::TurnEnd)
        .unwrap()
        .3
        .clone();
    let sess_shutdown = fx
        .regs
        .lifecycle()
        .iter()
        .find(|(ev, _, _, _)| *ev == LifecycleEvent::SessionShutdown)
        .unwrap()
        .3
        .clone();
    turn_end
        .handle(fx.hook_builder("coding-daily-s1").build_lifecycle(None, 0))
        .await
        .unwrap();
    sess_shutdown
        .handle(fx.hook_builder("coding-daily-s1").build_lifecycle(None, 0))
        .await
        .unwrap();
    assert_eq!(
        fx.host_state
            .lock()
            .unwrap()
            .llm_call_count
            .load(Ordering::SeqCst),
        0,
        "daily mode must not fire immediate LLM calls on TurnEnd or SessionShutdown"
    );

    // 2. Trigger manual daily consolidation via POST /extract/run -> extracts both sessions
    //    chronologically using plain snippet calls with byte-identical static system prefix!
    let ext_run = fx
        .call_http(
            ExtensionHttpMethod::Post,
            "/extract/run",
            &[],
            None,
            json!({ "runDream": true }),
        )
        .await;
    assert_eq!(ext_run.status, 200, "{}", ext_run.body);
    assert_eq!(ext_run.body["sessionsExtracted"], 2, "{}", ext_run.body);
    assert_eq!(ext_run.body["opsApplied"], 2, "{}", ext_run.body);
    assert!(
        ext_run.body["dreamScopesRun"].as_u64().unwrap_or(0) >= 1,
        "changed scopes should trigger dream: {}",
        ext_run.body
    );
    let persisted_ts = ext_run.body["lastDailyExtractAt"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!persisted_ts.is_empty());

    // Verify both extraction calls used identical static `system` message & NO `session_prefix`!
    {
        let st = fx.host_state.lock().unwrap();
        assert!(st.llm_requests.len() >= 2);
        let req0 = &st.llm_requests[0];
        let req1 = &st.llm_requests[1];
        assert!(req0.get("session_prefix").is_none_or(Value::is_null));
        assert!(req1.get("session_prefix").is_none_or(Value::is_null));
        assert_eq!(req0["messages"][0]["role"], "system");
        assert_eq!(
            req0["messages"][0]["content"], req1["messages"][0]["content"],
            "daily batch extraction must share byte-identical static system prompt prefix"
        );
    }

    // 3. Verify GET /timeline returns both episodes and both records merged chronologically.
    let tl_query = format!("scope={proj_scope}&includeHistory=true");
    let tl_resp = fx
        .call_http(
            ExtensionHttpMethod::Get,
            "/timeline",
            &[],
            Some(&tl_query),
            Value::Null,
        )
        .await;
    assert_eq!(tl_resp.status, 200);
    assert_eq!(tl_resp.body["scope"], proj_scope);
    assert_eq!(tl_resp.body["episodes"].as_array().unwrap().len(), 2);
    assert_eq!(tl_resp.body["records"].as_array().unwrap().len(), 2);
    assert_eq!(tl_resp.body["items"].as_array().unwrap().len(), 4);

    // 4. Verify POST /recall/debug exposes expanded ±1 episodes without removed KG/PPR fields.
    let debug_resp = fx
        .call_http(
            ExtensionHttpMethod::Post,
            "/recall/debug",
            &[],
            None,
            json!({
                "scopes": ["owner", proj_scope],
                "query": "Alice",
                "limit": 10
            }),
        )
        .await;
    assert_eq!(debug_resp.status, 200);
    assert!(
        !debug_resp.body["expandedEpisodes"]
            .as_array()
            .unwrap()
            .is_empty(),
        "expected ±1 expanded episodes in debug output: {}",
        debug_resp.body
    );

    // 5. Stop and restart extension against the SAME store_dir: `lastDailyExtractAt` must persist!
    fx.stop().await;

    let fx_restarted = EvalFixture::start_at(
        None,
        store_dir,
        workspace_dir,
        json!({ "embedding": { "mode": "none" }, "extractMode": "daily" }),
    )
    .await;
    let ov_after = fx_restarted
        .call_http(
            ExtensionHttpMethod::Get,
            "/overview",
            &[],
            None,
            Value::Null,
        )
        .await;
    assert_eq!(ov_after.status, 200);
    assert_eq!(ov_after.body["extractMode"], "daily");
    assert_eq!(
        ov_after.body["lastDailyExtractAt"].as_str(),
        Some(persisted_ts.as_str()),
        "last_daily_extract_at must survive daemon restart via meta table"
    );

    fx_restarted.stop().await;
    drop(temp);
}

#[tokio::test]
async fn eval_v22_extraction_window_lookback_suppression_cursor_safety_and_assistant_only_skip() {
    let fx = EvalFixture::start_with_config(json!({
        "embedding": { "mode": "none" },
        "extractMode": "daily",
        "extractionGuidance": "重点保留架构选型与持久化结论"
    }))
    .await;
    let prompt_build = fx.regs.prompt_build()[0].1.clone();
    let turn_end = fx
        .regs
        .lifecycle()
        .iter()
        .find(|(ev, _, _, _)| *ev == LifecycleEvent::TurnEnd)
        .unwrap()
        .3
        .clone();

    // Register coding root session `sess-v22`.
    prompt_build
        .handle(
            fx.hook_builder("sess-v22")
                .build_prompt_with_lineage(Vec::new(), None, None),
        )
        .await
        .unwrap();

    // 1. Seed initial turn (seq 1..2) + suppressed turn (seq 3..4) and advance cursor to seq 4
    //    via first extraction pass, then append seq 5..6 referencing seq 1..2.
    {
        let mut st = fx.host_state.lock().unwrap();
        st.events.insert(
            "sess-v22".into(),
            vec![
                user_event(
                    1,
                    "sess-v22",
                    "m1",
                    "请对比一下方案A（Redis）和方案B（SQLite WAL）",
                    "2026-12-10T09:00:00Z",
                ),
                assistant_event(
                    2,
                    "sess-v22",
                    "m2",
                    "方案对比：\n```rust\nfn omitted_demo() {}\n```\n结论：单机桌面场景推荐方案B（SQLite WAL）。",
                    "2026-12-10T09:00:10Z",
                ),
                user_event(
                    3,
                    "sess-v22",
                    "m3",
                    "这段别记，临时调试密码是 top-secret-9988",
                    "2026-12-10T09:01:00Z",
                ),
                assistant_event(
                    4,
                    "sess-v22",
                    "m4",
                    "明白，不会记录 top-secret-9988。",
                    "2026-12-10T09:01:05Z",
                ),
            ],
        );
        st.llm_responses.push(r#"{"ops":[]}"#.into());
    }

    // Fire TurnEnd on seq 3..4 so `suppressed_ranges` persists (3, 4).
    turn_end
        .handle(fx.hook_builder("sess-v22").build_lifecycle(
            Some(ExchangeSummary {
                user_message: "这段别记，临时调试密码是 top-secret-9988".into(),
                assistant_message: "明白，不会记录 top-secret-9988。".into(),
                user_message_id: Some(MessageId::new("m3")),
                assistant_message_id: Some(MessageId::new("m4")),
            }),
            2,
        ))
        .await
        .unwrap();

    // First batch advances extraction_cursors to seq 4.
    let first_run = fx
        .call_http(
            ExtensionHttpMethod::Post,
            "/extract/run",
            &[],
            None,
            json!({ "runDream": false }),
        )
        .await;
    assert_eq!(first_run.status, 200, "{}", first_run.body);

    // 2. Append an assistant-only + tool_result delta (seq 5..6) -> MUST skip LLM & advance cursor!
    let calls_before_assist_only = fx
        .host_state
        .lock()
        .unwrap()
        .llm_call_count
        .load(Ordering::SeqCst);
    {
        let mut st = fx.host_state.lock().unwrap();
        let evs = st.events.get_mut("sess-v22").unwrap();
        evs.push(assistant_event(
            5,
            "sess-v22",
            "m5-assist-only",
            "自动后台提醒：磁盘空间充足",
            "2026-12-10T09:05:00Z",
        ));
        evs.push(HostSessionEvent {
            seq: 6,
            id: "ev-6".into(),
            session_id: "sess-v22".into(),
            turn_id: Some("turn-6".into()),
            timestamp: "2026-12-10T09:05:01Z".into(),
            payload: json!({
                "type": "tool_result",
                "tool_call_id": "tc-1",
                "content": "ok"
            }),
        });
    }
    let assist_only_run = fx
        .call_http(
            ExtensionHttpMethod::Post,
            "/extract/run",
            &[],
            None,
            json!({ "runDream": false }),
        )
        .await;
    assert_eq!(assist_only_run.status, 200, "{}", assist_only_run.body);
    assert_eq!(
        fx.host_state
            .lock()
            .unwrap()
            .llm_call_count
            .load(Ordering::SeqCst),
        calls_before_assist_only,
        "assistant/tool-only delta must skip LLM calls completely"
    );

    // 3. Append new user confirmation turn (seq 7..8) referencing seq 1..2 across cursor=6!
    //    Lookback before cursor=6 must skip suppressed seq 3..4, see seq 1..2 (or seq 5 assistant
    //    + seq 1 user? Wait: seq 5 is assistant and seq 2 is assistant, lookback walks back until
    //    finding user or 2 msgs; let's verify suppressed seq 3..4 NEVER leaks and extractionGuidance
    //    stays in dynamic user message while system prompt stays byte-identical!).
    let proj_scope = format!("project:{}", project_key_from_path(&fx.workspace_dir));
    {
        let mut st = fx.host_state.lock().unwrap();
        // Reset session to clean seq 1..2 (kept), 3..4 (suppressed), 5..6 (new user turn) on a
        // fresh session `sess-lookback` so cursor=4 sits right after suppressed (3..4) and seq 1..2
        // is the exact preceding 1 turn!
        st.events.insert(
            "sess-lookback".into(),
            vec![
                user_event(
                    1,
                    "sess-lookback",
                    "lb-u1",
                    "请对比方案A和方案B",
                    "2026-12-11T09:00:00Z",
                ),
                assistant_event(
                    2,
                    "sess-lookback",
                    "lb-a1",
                    "```rust\nfn omitted_in_lookback() {}\n```\n推荐方案B（SQLite WAL）",
                    "2026-12-11T09:00:10Z",
                ),
                user_event(
                    3,
                    "sess-lookback",
                    "lb-u2-sup",
                    "这段别记，银行卡号 6222-secret",
                    "2026-12-11T09:01:00Z",
                ),
                assistant_event(
                    4,
                    "sess-lookback",
                    "lb-a2-sup",
                    "好的不记录 6222-secret",
                    "2026-12-11T09:01:05Z",
                ),
            ],
        );
        st.llm_responses.push(r#"{"ops":[]}"#.into());
    }
    prompt_build
        .handle(
            fx.hook_builder("sess-lookback")
                .build_prompt_with_lineage(Vec::new(), None, None),
        )
        .await
        .unwrap();
    turn_end
        .handle(fx.hook_builder("sess-lookback").build_lifecycle(
            Some(ExchangeSummary {
                user_message: "这段别记，银行卡号 6222-secret".into(),
                assistant_message: "好的不记录 6222-secret".into(),
                user_message_id: Some(MessageId::new("lb-u2-sup")),
                assistant_message_id: Some(MessageId::new("lb-a2-sup")),
            }),
            2,
        ))
        .await
        .unwrap();
    let _ = fx
        .call_http(
            ExtensionHttpMethod::Post,
            "/extract/run",
            &[],
            None,
            json!({ "runDream": false }),
        )
        .await;

    // Now append seq 5..6 ("就按昨天说的方案B来") and have LLM emit:
    // - one VALID op citing primary user `lb-u3`,
    // - one INVALID op trying to cite leading context `lb-u1` (must be dropped!),
    // - one INVALID op trying to cite primary assistant `lb-a3` (must be dropped!).
    {
        let mut st = fx.host_state.lock().unwrap();
        let evs = st.events.get_mut("sess-lookback").unwrap();
        evs.push(user_event(
            5,
            "sess-lookback",
            "lb-u3",
            "对，就按昨天说的方案B来",
            "2026-12-12T10:00:00Z",
        ));
        evs.push(assistant_event(
            6,
            "sess-lookback",
            "lb-a3",
            "好的，已确认采用 SQLite WAL。",
            "2026-12-12T10:00:05Z",
        ));
        st.llm_responses.push(
            json!({
                "ops": [
                    {
                        "op": "ADD",
                        "scope": proj_scope,
                        "kind": "decision",
                        "topic": "storage",
                        "content": "决定采用方案B（SQLite WAL）作为持久化存储",
                        "evidenceMessageIds": ["lb-u3"]
                    },
                    {
                        "op": "ADD",
                        "scope": "owner",
                        "kind": "fact",
                        "content": "试图引用前导只读上下文的非法条目",
                        "evidenceMessageIds": ["lb-u1"]
                    },
                    {
                        "op": "ADD",
                        "scope": "owner",
                        "kind": "fact",
                        "content": "试图引用主区 assistant 的非法条目",
                        "evidenceMessageIds": ["lb-a3"]
                    }
                ]
            })
            .to_string(),
        );
    }

    let lookback_run = fx
        .call_http(
            ExtensionHttpMethod::Post,
            "/extract/run",
            &[],
            None,
            json!({ "runDream": false }),
        )
        .await;
    assert_eq!(lookback_run.status, 200, "{}", lookback_run.body);
    assert_eq!(lookback_run.body["opsApplied"], 1, "{}", lookback_run.body);
    assert_eq!(lookback_run.body["opsDropped"], 2, "{}", lookback_run.body);

    // Inspect captured LLM request for `sess-lookback` resumed extraction.
    {
        let st = fx.host_state.lock().unwrap();
        let last_req = st
            .llm_requests
            .last()
            .expect("captured lookback LLM request");
        let sys_text = last_req["messages"][0]["content"][0]["text"]
            .as_str()
            .unwrap();
        let user_text = last_req["messages"][1]["content"][0]["text"]
            .as_str()
            .unwrap();
        // Static system prompt has owner vs project rules and NEVER contains extractionGuidance.
        assert!(sys_text.contains("## Scope Classification (`owner` vs `project:<key>`)"));
        assert!(!sys_text.contains("重点保留架构选型与持久化结论"));
        // Dynamic user prompt carries extractionGuidance, LEADING CONTEXT (seq 1..2 with folded
        // code block, zero suppressed 6222-secret, zero msg_id on leading/assistant), and PRIMARY.
        assert!(user_text.contains("## User Extraction Guidance\n重点保留架构选型与持久化结论"));
        assert!(user_text.contains("### LEADING CONTEXT (READ-ONLY — DO NOT EXTRACT)"));
        assert!(user_text.contains("推荐方案B（SQLite WAL）"));
        assert!(user_text.contains("[code block omitted]"));
        assert!(!user_text.contains("omitted_in_lookback"));
        assert!(
            !user_text.contains("6222-secret"),
            "suppressed range must NEVER leak into leading lookback context: {user_text}"
        );
        assert!(!user_text.contains("msg_id=lb-u1"));
        assert!(!user_text.contains("msg_id=lb-a1"));
        assert!(!user_text.contains("msg_id=lb-a3"));
        assert!(user_text.contains("[msg_id=lb-u3 seq=5 "));
    }

    // 4. Multi-batch cursor safety: 52 messages (batches of 48 + 4) where batch 2 fails JSON parse;
    //    cursor MUST stop at batch 1's last primary seq (48), NOT trailing context seq (50), so
    //    a subsequent run extracts batch 2 cleanly!
    {
        let mut st = fx.host_state.lock().unwrap();
        let mut big_events = Vec::new();
        for i in 1..=52u64 {
            if i % 2 == 1 {
                big_events.push(user_event(
                    i,
                    "sess-cursor-safe",
                    &format!("cs-m{i}"),
                    &format!("第 {i} 条用户偏好消息"),
                    "2026-12-12T11:00:00Z",
                ));
            } else {
                big_events.push(assistant_event(
                    i,
                    "sess-cursor-safe",
                    &format!("cs-m{i}"),
                    &format!("第 {i} 条助手回复"),
                    "2026-12-12T11:00:05Z",
                ));
            }
        }
        st.events.insert("sess-cursor-safe".into(), big_events);
        // Batch 1 (seq 1..=48) succeeds with 1 ADD; Batch 2 (seq 49..=52, len=4 so no split) fails JSON.
        st.llm_responses.push(
            json!({
                "ops": [{
                    "op": "ADD",
                    "scope": "owner",
                    "kind": "fact",
                    "content": "批次1提取的持久事实",
                    "evidenceMessageIds": ["cs-m1"]
                }]
            })
            .to_string(),
        );
        st.llm_responses.push("NOT VALID JSON".into());
    }
    prompt_build
        .handle(
            fx.hook_builder("sess-cursor-safe")
                .build_prompt_with_lineage(Vec::new(), None, None),
        )
        .await
        .unwrap();

    let partial_err = fx
        .call_service(
            EXT_ID,
            "memory.ingest@2",
            json!({
                "sessionId": "sess-cursor-safe",
                "targetScopes": ["owner"],
                "asyncMode": false
            }),
        )
        .await;
    assert!(
        partial_err.is_err(),
        "batch 2 parse error should fail the ingest call after batch 1 commits: {partial_err:?}"
    );
    let recs_after_partial = fx
        .call_http(
            ExtensionHttpMethod::Get,
            "/records",
            &[],
            Some("scope=owner&status=active"),
            Value::Null,
        )
        .await;
    assert_eq!(recs_after_partial.status, 200);
    assert!(
        recs_after_partial.body["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["content"] == "批次1提取的持久事实"),
        "batch 1 record must already be durably committed before batch 2 failed: {}",
        recs_after_partial.body
    );

    // Retry: Batch 2 (seq 49..=52) must NOT have been skipped by Batch 1's trailing context!
    {
        let mut st = fx.host_state.lock().unwrap();
        st.llm_responses.push(
            json!({
                "ops": [{
                    "op": "ADD",
                    "scope": "owner",
                    "kind": "fact",
                    "content": "批次2成功补抽的持久事实",
                    "evidenceMessageIds": ["cs-m49"]
                }]
            })
            .to_string(),
        );
    }
    let retry_run = fx
        .call_service(
            EXT_ID,
            "memory.ingest@2",
            json!({
                "sessionId": "sess-cursor-safe",
                "targetScopes": ["owner"],
                "asyncMode": false
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        retry_run["opsApplied"], 1,
        "batch 2 starting at seq 49 must be extracted on retry (not skipped by trailing context): {retry_run}"
    );
    {
        let st = fx.host_state.lock().unwrap();
        let retry_req = st.llm_requests.last().unwrap();
        let retry_user = retry_req["messages"][1]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(
            retry_user.contains("[msg_id=cs-m49 seq=49 "),
            "retry must start primary transcript at seq 49: {retry_user}"
        );
        assert!(
            retry_user.contains("### LEADING CONTEXT (READ-ONLY — DO NOT EXTRACT)")
                && retry_user.contains("第 47 条用户偏好消息"),
            "retry batch 2 must mount seq 47..48 as read-only leading context: {retry_user}"
        );
    }

    fx.stop().await;
}

#[tokio::test]
async fn eval_v22_owner_root_social_search_and_owner_dm_turn_end_suppression() {
    let fx = EvalFixture::start().await;
    let prompt_build = fx.regs.prompt_build()[0].1.clone();
    let turn_end = fx
        .regs
        .lifecycle()
        .iter()
        .find(|(ev, _, _, _)| *ev == LifecycleEvent::TurnEnd)
        .unwrap()
        .3
        .clone();

    // 1. Seed owner, person, and group records.
    fx.call_service(
        "astrcode.memory",
        "memory.record.upsert@2",
        json!({
            "scope": "owner",
            "kind": "fact",
            "content": "Owner 的私人偏好：喜欢清晨喝手冲咖啡"
        }),
    )
    .await
    .unwrap();
    fx.call_service(
        "astrcode-channels",
        "memory.record.upsert@2",
        json!({
            "scope": "person:telegram:alice",
            "kind": "fact",
            "content": "Alice 住在京都并且喜欢拉面"
        }),
    )
    .await
    .unwrap();
    fx.call_service(
        "astrcode-channels",
        "memory.record.upsert@2",
        json!({
            "scope": "group:telegram:-777",
            "kind": "decision",
            "content": "周末爬山群决定周六八点在京都站集合"
        }),
    )
    .await
    .unwrap();

    // Register sessions:
    // - coding root (`coding-root`)
    // - coding subagent (`coding-sub`, parent=`coding-root`)
    // - channels Owner DM root (`chan-owner-dm`)
    // - channels stranger DM (`chan-bob-dm`)
    // - channels group chat (`chan-group-777`)
    prompt_build
        .handle(
            fx.hook_builder("coding-root")
                .build_prompt_with_lineage(Vec::new(), None, None),
        )
        .await
        .unwrap();
    prompt_build
        .handle(fx.hook_builder("coding-sub").build_prompt_with_lineage(
            Vec::new(),
            None,
            Some("coding-root".into()),
        ))
        .await
        .unwrap();
    fx.call_service(
        "astrcode-channels",
        "memory.context.bind@2",
        json!({
            "sessionId": "chan-owner-dm",
            "surface": "direct",
            "counterpart": "owner"
        }),
    )
    .await
    .unwrap();
    fx.call_service(
        "astrcode-channels",
        "memory.context.bind@2",
        json!({
            "sessionId": "chan-bob-dm",
            "surface": "direct",
            "counterpart": "person:telegram:bob"
        }),
    )
    .await
    .unwrap();
    fx.call_service(
        "astrcode-channels",
        "memory.context.bind@2",
        json!({
            "sessionId": "chan-group-777",
            "surface": "group",
            "counterpart": "group:telegram:-777"
        }),
    )
    .await
    .unwrap();

    // 2. Default `memory_search` in coding root NEVER includes social (`person`/`group`) scopes.
    let default_search = fx
        .call_tool("coding-root", "memory_search", json!({ "query": "京都" }))
        .await;
    assert!(!default_search.is_error, "{}", default_search.content);
    let default_json: Value = serde_json::from_str(&default_search.content).unwrap();
    assert_eq!(default_json["count"], 0);

    // 3. Owner coding root explicit `scope="social"` returns both `person` and `group` hits marked
    //    `untrustedSource: true`, and explicit `person:telegram:alice` also succeeds.
    let social_search = fx
        .call_tool(
            "coding-root",
            "memory_search",
            json!({ "query": "京都", "scope": "social" }),
        )
        .await;
    assert!(!social_search.is_error, "{}", social_search.content);
    let social_json: Value = serde_json::from_str(&social_search.content).unwrap();
    let social_recs = social_json["records"].as_array().unwrap();
    assert_eq!(social_recs.len(), 2, "{social_json}");
    assert!(social_recs.iter().all(|r| r["untrustedSource"] == true));

    let alice_search = fx
        .call_tool(
            "coding-root",
            "memory_search",
            json!({ "query": "拉面", "scope": "person:telegram:alice" }),
        )
        .await;
    assert!(!alice_search.is_error, "{}", alice_search.content);
    let alice_json: Value = serde_json::from_str(&alice_search.content).unwrap();
    assert_eq!(alice_json["count"], 1, "{alice_json}");
    assert_eq!(alice_json["records"][0]["untrustedSource"], true);

    // 4. Channels Owner DM root session ALSO supports `scope="social"` with `untrustedSource: true`.
    let dm_social = fx
        .call_tool(
            "chan-owner-dm",
            "memory_search",
            json!({ "query": "京都", "scope": "social" }),
        )
        .await;
    assert!(!dm_social.is_error, "{}", dm_social.content);
    let dm_social_json: Value = serde_json::from_str(&dm_social.content).unwrap();
    assert_eq!(dm_social_json["count"], 2, "{dm_social_json}");
    assert!(
        dm_social_json["records"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["untrustedSource"] == true)
    );

    // 5. Subagent, stranger DM, and group chat MUST be denied `scope="social"` and foreign social scopes!
    for sid in ["coding-sub", "chan-bob-dm", "chan-group-777"] {
        assert!(
            fx.call_tool_raw(
                sid,
                "memory_search",
                json!({ "query": "京都", "scope": "social" }),
            )
            .await
            .is_err(),
            "{sid} must be denied scope=social"
        );
        assert!(
            fx.call_tool_raw(
                sid,
                "memory_search",
                json!({ "query": "拉面", "scope": "person:telegram:alice" }),
            )
            .await
            .is_err(),
            "{sid} must be denied foreign person scope"
        );
    }
    // Group chat & stranger DM can NEVER read owner scope.
    for sid in ["chan-bob-dm", "chan-group-777"] {
        let owner_attempt = fx
            .call_tool(
                sid,
                "memory_search",
                json!({ "query": "手冲咖啡", "scope": "owner" }),
            )
            .await;
        assert!(!owner_attempt.is_error, "{}", owner_attempt.content);
        let owner_json: Value = serde_json::from_str(&owner_attempt.content).unwrap();
        assert_eq!(
            owner_json["count"], 0,
            "{sid} must never read owner scope: {owner_json}"
        );
    }

    // 6. Channels Owner DM (`direct + owner`) `TurnEnd` with "这段别记" persists `suppressed_ranges`
    //    WITHOUT marking the session for `memory` auto-extraction!
    {
        let mut st = fx.host_state.lock().unwrap();
        st.events.insert(
            "chan-owner-dm".into(),
            vec![
                user_event(
                    1,
                    "chan-owner-dm",
                    "dm-u1",
                    "这段别记，私人银行验证码 556677",
                    "2026-12-12T12:00:00Z",
                ),
                assistant_event(
                    2,
                    "chan-owner-dm",
                    "dm-a1",
                    "好的，不会记录这条消息。",
                    "2026-12-12T12:00:02Z",
                ),
            ],
        );
    }
    turn_end
        .handle(fx.hook_builder("chan-owner-dm").build_lifecycle(
            Some(ExchangeSummary {
                user_message: "这段别记，私人银行验证码 556677".into(),
                assistant_message: "好的，不会记录这条消息。".into(),
                user_message_id: Some(MessageId::new("dm-u1")),
                assistant_message_id: Some(MessageId::new("dm-a1")),
            }),
            1,
        ))
        .await
        .unwrap();

    // `memory`'s own `/extract/run` must NOT auto-extract the channels session.
    let mem_daily = fx
        .call_http(
            ExtensionHttpMethod::Post,
            "/extract/run",
            &[],
            None,
            json!({ "runDream": false }),
        )
        .await;
    assert_eq!(mem_daily.status, 200);
    assert_eq!(mem_daily.body["sessionsExtracted"], 0);

    // When channels invokes `memory.ingest@2` for `chan-owner-dm`, the suppressed turn MUST be
    // skipped cleanly with 0 LLM calls!
    let ingest_res = fx
        .call_service(
            "astrcode-channels",
            "memory.ingest@2",
            json!({
                "sessionId": "chan-owner-dm",
                "speakers": { "dm-u1": "owner" },
                "targetScopes": ["owner"],
                "surface": "direct",
                "asyncMode": false
            }),
        )
        .await
        .unwrap();
    assert_eq!(ingest_res["skippedEmpty"], true, "{ingest_res}");
    assert_eq!(
        fx.host_state
            .lock()
            .unwrap()
            .llm_call_count
            .load(Ordering::SeqCst),
        0,
        "suppressed Owner DM turn must skip LLM extraction completely"
    );

    fx.stop().await;
}
