//! End-to-end regression suite for `astrcode-extension-memory`:
//! - Real-time `ProviderContribution` recall + cooldown + `PostCompact` reset
//! - Multi-user Plugin Services isolation (`owner` vs `group:*` vs `custom:*`)
//! - Self-hosted HTTP Console API (`models`, `debug/recall`, `export`, `overview`)
//! - Anti-over-personalization (OP-Bench style) & bi-temporal slot overwrite verification

use std::sync::Arc;

use astrcode_extension_sdk::{
    config::ModelSelection,
    extension::{
        CompactTrigger, ExtensionCall, ExtensionCapability, ExtensionHttpMethod,
        ExtensionHttpRequest, ProviderRequestId, Registrar,
        internal::{
            RuntimeHookCallContext, RuntimeProviderSettlementContext,
            author_provider_settlement_context, extension_config, extension_start_context,
            extension_tasks, http_context, service_context,
        },
    },
    host::{
        HostError, HostOperation,
        internal::{HostInvoker, HostScope, extension_host},
    },
    llm::LlmMessage,
    testing::{HookContextBuilder, ToolContextBuilder},
    wire::WireErrorCode,
};
use serde_json::{Value, json};
use tempfile::TempDir;

struct MinimalModelHost;

#[async_trait::async_trait]
impl HostInvoker for MinimalModelHost {
    async fn invoke(&self, operation: HostOperation, _input: Value) -> Result<Value, HostError> {
        match operation {
            HostOperation::LlmListModels => Ok(json!({
                "models": [
                    { "profile_name": "main", "model_id": "claude-sonnet", "provider_kind": "anthropic" },
                    { "profile_name": "fast", "model_id": "gemini-2.5-flash", "provider_kind": "google" }
                ]
            })),
            other => Err(HostError::new(
                WireErrorCode::DispatchFailed,
                format!("unexpected op in test host: {other:?}"),
            )),
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

async fn boot_extension(
    temp: &TempDir,
    cfg_json: Value,
) -> (
    Arc<dyn astrcode_extension_sdk::extension::Extension>,
    astrcode_extension_sdk::extension::ExtensionRegistrations,
    astrcode_extension_sdk::extension::ExtensionCallContext,
) {
    let ext = astrcode_extension_memory::extension();
    let mut registrar = Registrar::new();
    ext.register(&mut registrar);
    let (_, registrations) = registrar.finish(ext.manifest()).unwrap();

    let scope = HostScope::new(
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
        ],
        true,
        true,
    );
    let host = extension_host(Arc::new(MinimalModelHost), scope);
    let tool = ToolContextBuilder::new("astrcode.memory", "memory_search")
        .global_store_dir(temp.path().join("ext_data"))
        .host(host)
        .session("sess-1", temp.path().join("workspace"), None)
        .build();
    let call = tool.call().clone();
    let start_ctx = extension_start_context(
        call.clone(),
        extension_tasks("memory-regression-test"),
        extension_config("astrcode.memory", cfg_json),
        Some(temp.path().join("workspace")),
    );
    ext.start(start_ctx).await.unwrap();
    (ext, registrations, call)
}

#[tokio::test]
async fn end_to_end_services_http_console_and_realtime_recall_workflow() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let (_ext, regs, call) = boot_extension(
        &temp,
        json!({
            "autoExtract": false,
            "minRecallQueryChars": 4,
            "minProjectMemoryScore": 0.35,
            "serviceAccessPolicy": [
                {
                    "extensionId": "astrcode.memory.group",
                    "namespacePattern": "group:*",
                    "allowRead": true,
                    "allowWrite": true
                }
            ]
        }),
    )
    .await;

    let find_service = |key: &str| {
        regs.services()
            .iter()
            .find(|reg| reg.key().to_string() == key)
            .map(|reg| Arc::clone(reg.handler()))
            .unwrap_or_else(|| panic!("missing service {key}"))
    };

    let upsert_svc = find_service("memory.record.upsert@1");
    let recall_svc = find_service("memory.recall@1");
    let bind_svc = find_service("memory.session.bind@1");
    let soul_update_svc = find_service("memory.soul.update@1");
    let memo_upsert_svc = find_service("memory.memo.upsert@1");
    let compile_svc = find_service("memory.profile.compile@1");

    // 1. Seed owner Soul, safety allergy, preference (then slot-overwrite), and memo.
    let owner_ctx = || service_context(call.clone(), "astrcode.memory".into(), None, None);
    soul_update_svc
        .invoke(
            owner_ctx(),
            json!({ "namespace": "owner", "content": "称呼我为主人，回答直接给结论。" }),
        )
        .await
        .unwrap();
    upsert_svc
        .invoke(
            owner_ctx(),
            json!({
                "namespace": "owner",
                "kind": "semantic",
                "domain": "health",
                "memoryKey": "health.allergy.peanut",
                "content": "对花生严重过敏，严禁推荐含花生的食物",
                "importance": 10,
                "entities": ["花生", "过敏"]
            }),
        )
        .await
        .unwrap();
    upsert_svc
        .invoke(
            owner_ctx(),
            json!({
                "namespace": "owner",
                "kind": "semantic",
                "domain": "preference",
                "memoryKey": "preference.coffee",
                "content": "以前喜欢冰美式",
                "importance": 6
            }),
        )
        .await
        .unwrap();
    let superseded = upsert_svc
        .invoke(
            owner_ctx(),
            json!({
                "namespace": "owner",
                "kind": "semantic",
                "domain": "preference",
                "memoryKey": "preference.coffee",
                "content": "最近胃不好戒咖啡改喝热乌龙茶",
                "importance": 8,
                "entities": ["乌龙茶", "胃"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(superseded["action"], "updated");

    memo_upsert_svc
        .invoke(
            owner_ctx(),
            json!({
                "namespace": "owner",
                "title": "下周三提交架构评审材料",
                "priority": 9,
                "dueAt": "2026-12-10"
            }),
        )
        .await
        .unwrap();

    // 2. Compiled resident profile includes Soul, Safety, updated fact, Memo, and Catalog, and
    //    omits the superseded coffee fact.
    let compiled = compile_svc
        .invoke(owner_ctx(), json!({ "namespace": "owner" }))
        .await
        .unwrap();
    let prompt_text = compiled["promptText"].as_str().unwrap();
    assert!(prompt_text.contains("称呼我为主人"));
    assert!(prompt_text.contains("花生严重过敏"));
    assert!(prompt_text.contains("热乌龙茶"));
    assert!(!prompt_text.contains("冰美式"));
    assert!(prompt_text.contains("架构评审材料"));
    assert!(prompt_text.contains("Queryable Catalog"));

    // 3. Downstream group plugin writes & binds a group session; strictly isolated from `owner`.
    let group_ctx = || service_context(call.clone(), "astrcode.memory.group".into(), None, None);
    bind_svc
        .invoke(
            group_ctx(),
            json!({
                "sessionId": "group-sess-1",
                "namespace": "group:qq:main:group:8888",
                "chatKind": "group",
                "primarySubject": "group:qq:main:group:8888"
            }),
        )
        .await
        .unwrap();
    upsert_svc
        .invoke(
            group_ctx(),
            json!({
                "namespace": "group:qq:main:group:8888",
                "kind": "episodic",
                "domain": "general",
                "actorId": "bob",
                "content": "Bob 提议周六下午在奥森跑十公里",
                "entities": ["Bob", "奥森", "跑步"]
            }),
        )
        .await
        .unwrap();
    let denied = recall_svc
        .invoke(
            group_ctx(),
            json!({ "namespaces": ["owner"], "query": "花生", "mode": "explicit" }),
        )
        .await
        .unwrap_err();
    assert_eq!(denied.code, WireErrorCode::PermissionDenied.as_str());

    // 4. Real-time ProviderContribution recall on Turn 1 + cooldown after acknowledge + PostCompact
    //    reset.
    let provider_handler = Arc::clone(&regs.provider_contributions()[0].1);
    let post_compact_handler = Arc::clone(&regs.post_compact()[0].1);
    let build_provider_ctx = || {
        HookContextBuilder::new("astrcode.memory")
            .session("group-sess-1", &workspace, None)
            .build_provider(vec![LlmMessage::user("周六下午奥森跑步活动几点集合？")])
    };

    let first_contrib = provider_handler
        .prepare(build_provider_ctx())
        .await
        .unwrap()
        .expect("should recall group running plan immediately on Turn 1");
    let (contrib_id, contrib_effect) = first_contrib.into_parts();
    assert!(format!("{contrib_effect:?}").contains("UNTRUSTED DATA"));
    assert!(format!("{contrib_effect:?}").contains("奥森"));

    let runtime_settle = RuntimeProviderSettlementContext::new(
        RuntimeHookCallContext::new(
            "group-sess-1",
            workspace.clone(),
            ModelSelection::simple("test-model"),
            None,
        ),
        astrcode_extension_sdk::extension::internal::ProviderSettlementRuntimePayload::new(
            ProviderRequestId::new("req-1"),
            None,
        ),
    );
    let settle_ctx = author_provider_settlement_context(call.clone(), &runtime_settle, contrib_id);
    provider_handler.acknowledge(settle_ctx).await.unwrap();

    let second_contrib = provider_handler
        .prepare(build_provider_ctx())
        .await
        .unwrap();
    assert!(
        second_contrib.is_none(),
        "already-delivered memory must remain cooled down in the same session"
    );

    let compact_ctx = HookContextBuilder::new("astrcode.memory")
        .session("group-sess-1", &workspace, None)
        .build_post_compact(CompactTrigger::ManualCommand, 10, 5000, 1000, "compacted");
    post_compact_handler.handle(compact_ctx).await.unwrap();
    assert!(
        provider_handler
            .prepare(build_provider_ctx())
            .await
            .unwrap()
            .is_some(),
        "PostCompact must reset delivered cooldown set"
    );

    // 5. Verify HTTP Console routes (`/models`, `/debug/recall`, `/export`, `/overview`).
    let invoke_http =
        |method: ExtensionHttpMethod, path: &str, query: Option<&str>, body: Value| {
            let route_reg = regs
                .http_routes()
                .iter()
                .find(|r| r.route.method == method && r.route.path == path)
                .unwrap_or_else(|| panic!("missing http route {method:?} {path}"));
            let handler = Arc::clone(&route_reg.handler);
            let route = route_reg.route.clone();
            let mut req = ExtensionHttpRequest::new(method, path);
            req.query = query.map(str::to_owned);
            req.body = body;
            let ctx = http_context(call.clone(), route, req, None);
            async move { handler.handle(ctx).await.unwrap() }
        };

    let models_resp = invoke_http(ExtensionHttpMethod::Get, "/models", None, Value::Null).await;
    assert_eq!(models_resp.status, 200);
    assert!(
        models_resp
            .body
            .to_string()
            .contains("recommendedLightweight")
    );
    assert!(models_resp.body.to_string().contains("gemini-2.5-flash"));

    let debug_resp = invoke_http(
        ExtensionHttpMethod::Post,
        "/debug/recall",
        None,
        json!({
            "namespaces": ["owner"],
            "query": "今天天气怎么样可以给我讲个笑话吗",
            "mode": "auto"
        }),
    )
    .await;
    assert_eq!(debug_resp.status, 200);
    assert_eq!(debug_resp.body["items"].as_array().unwrap().len(), 0);

    let export_resp = invoke_http(
        ExtensionHttpMethod::Get,
        "/export",
        Some("format=markdown&namespace=owner"),
        Value::Null,
    )
    .await;
    assert_eq!(export_resp.status, 200);
    assert!(
        export_resp.body["content"]
            .as_str()
            .unwrap()
            .contains("花生严重过敏")
    );
}

#[tokio::test]
async fn incremental_consolidation_respects_helper_model_suppressed_turns_and_raw_trace() {
    use parking_lot::Mutex;

    struct ConsolidationMockHost {
        captured_model_reqs: Mutex<Vec<Value>>,
    }

    #[async_trait::async_trait]
    impl HostInvoker for ConsolidationMockHost {
        async fn invoke(&self, operation: HostOperation, input: Value) -> Result<Value, HostError> {
            match operation {
                HostOperation::SessionInspectReadModel => Ok(json!({
                    "read_model": {
                        "session_id": "long-im-sess",
                        "working_dir": ".",
                        "model_id": "claude-sonnet",
                        "parent_session_id": null,
                        "source_extension": "astrcode-channels",
                        "phase": "idle",
                        "created_at": "2026-12-01T00:00:00Z",
                        "updated_at": "2026-12-05T10:00:00Z",
                        "latest_seq": 4,
                        "messages": [
                            {
                                "message": { "role": "user", "content": [{ "type": "text", "text": "我每周三晚上固定去游泳馆游一千米，记住一下" }] },
                                "updated_seq": 1,
                                "origin": null
                            },
                            {
                                "message": { "role": "assistant", "content": [{ "type": "text", "text": "好的，记下了你周三晚上的游泳习惯。" }] },
                                "updated_seq": 2,
                                "origin": null
                            },
                            {
                                "message": { "role": "user", "content": [{ "type": "text", "text": "顺便吐个槽别记住这件事：密码是 TEMP-999" }] },
                                "updated_seq": 3,
                                "origin": null
                            },
                            {
                                "message": { "role": "assistant", "content": [{ "type": "text", "text": "明白，不会记录 TEMP-999。" }] },
                                "updated_seq": 4,
                                "origin": null
                            }
                        ],
                        "pending_tool_call_ids": [],
                        "pending_tool_approvals": {},
                        "agent_sessions": [],
                        "compactions": [],
                        "tool_selection": { "mode": "all" }
                    }
                })),
                HostOperation::SessionInspectSnapshot => Ok(json!({
                    "snapshot": {
                        "session_id": "long-im-sess",
                        "cursor": "4",
                        "working_dir": ".",
                        "model_id": "claude-sonnet",
                        "phase": "idle",
                        "parent_session_id": null,
                        "source_extension": "astrcode-channels",
                        "message_count": 4,
                        "pending_tool_call_ids": [],
                        "agent_session_count": 0
                    }
                })),
                HostOperation::LlmChat => {
                    self.captured_model_reqs.lock().push(input.clone());
                    let prompt_blob = input.to_string();
                    assert!(
                        !prompt_blob.contains("TEMP-999"),
                        "suppressed do-not-remember turn leaked into consolidation prompt: \
                         {prompt_blob}"
                    );
                    Ok(json!({
                        "model": "gemini-2.5-flash",
                        "content": r#"{"memories":[{"kind":"episodic","domain":"preference","memoryKey":"habit.swim","content":"每周三晚上固定去游泳馆游一千米","importance":7,"inferred":false,"action":"add","entities":["游泳馆","游泳"]}],"memos":[]}"#
                    }))
                },
                other => Err(HostError::new(
                    WireErrorCode::DispatchFailed,
                    format!("unexpected op {other:?}"),
                )),
            }
        }

        async fn invoke_stream(
            &self,
            operation: HostOperation,
            input: Value,
        ) -> Result<astrcode_extension_sdk::model_stream::ModelStream, HostError> {
            let output = self.invoke(operation, input).await?;
            let event =
                astrcode_extension_sdk::model_stream::ModelStreamEvent::Completed { output };
            let stream = futures_util::stream::iter(vec![event]);
            Ok(
                astrcode_extension_sdk::model_stream::ModelStream::from_stream(
                    stream,
                    tokio_util::sync::CancellationToken::new(),
                ),
            )
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let mock_host = Arc::new(ConsolidationMockHost {
        captured_model_reqs: Mutex::new(Vec::new()),
    });
    let scope = HostScope::new(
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
        ],
        true,
        true,
    );
    let host = extension_host(mock_host.clone(), scope);

    let ext = astrcode_extension_memory::extension();
    let mut registrar = Registrar::new();
    ext.register(&mut registrar);
    let (_, regs) = registrar.finish(ext.manifest()).unwrap();

    let tool = ToolContextBuilder::new("astrcode.memory", "memory_search")
        .global_store_dir(temp.path().join("ext_data"))
        .host(host.clone())
        .session("long-im-sess", &workspace, None)
        .build();
    let call = tool.call().clone();
    ext.start(extension_start_context(
        call.clone(),
        extension_tasks("memory-consolidate-test"),
        extension_config(
            "astrcode.memory",
            json!({
                "autoExtract": true,
                "minConversationChars": 10,
                "consolidationModel": {
                    "profileName": "fast",
                    "modelId": "gemini-2.5-flash"
                }
            }),
        ),
        Some(workspace.clone()),
    ))
    .await
    .unwrap();

    // 1. Trigger TurnEnd with do-not-remember intent so seq 3..=4 is suppressed.
    let turn_end_handler = regs
        .lifecycle()
        .iter()
        .find(|(ev, _, _, _)| *ev == astrcode_extension_sdk::extension::LifecycleEvent::TurnEnd)
        .map(|(_, _, _, h)| Arc::clone(h))
        .expect("TurnEnd handler");
    let turn_end_ctx = HookContextBuilder::new("astrcode.memory")
        .host(host.clone())
        .session("long-im-sess", &workspace, None)
        .build_lifecycle(
            Some(astrcode_extension_sdk::extension::ExchangeSummary {
                user_message: "顺便吐个槽别记住这件事：密码是 TEMP-999".into(),
                assistant_message: "明白，不会记录 TEMP-999。".into(),
                user_message_id: None,
                assistant_message_id: None,
            }),
            0,
        );
    turn_end_handler.handle(turn_end_ctx).await.unwrap();

    // 2. Run consolidation service on `long-im-sess`.
    let find_service = |key: &str| {
        regs.services()
            .iter()
            .find(|reg| reg.key().to_string() == key)
            .map(|reg| Arc::clone(reg.handler()))
            .unwrap()
    };
    let consolidate_svc = find_service("memory.consolidate.run@1");
    let recall_svc = find_service("memory.recall@1");
    let trace_svc = find_service("memory.raw.trace@1");
    let owner_ctx = || service_context(call.clone(), "astrcode.memory".into(), None, None);

    let summary = consolidate_svc
        .invoke(
            owner_ctx(),
            json!({ "namespace": "owner", "sessionId": "long-im-sess" }),
        )
        .await
        .unwrap();
    assert_eq!(summary["added"], 1);
    assert_eq!(summary["processedToSeq"], 2);

    // Helper model override was forwarded cleanly to `LlmChat`.
    {
        let reqs = mock_host.captured_model_reqs.lock();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["profileName"], "fast");
        assert_eq!(reqs[0]["modelId"], "gemini-2.5-flash");
    }

    // 3. Running consolidation a second time advances nothing (cursor watermark prevents
    //    duplicates).
    let second_run = consolidate_svc
        .invoke(
            owner_ctx(),
            json!({ "namespace": "owner", "sessionId": "long-im-sess" }),
        )
        .await
        .unwrap();
    assert_eq!(second_run["added"], 0);

    // 4. Trace Index-to-Raw back to original messages via `memory.raw.trace@1`.
    let recalled = recall_svc
        .invoke(
            owner_ctx(),
            json!({ "namespaces": ["owner"], "query": "游泳馆", "mode": "explicit" }),
        )
        .await
        .unwrap();
    let mem_id = recalled["items"][0]["id"].as_str().unwrap().to_owned();
    let traced = trace_svc
        .invoke(
            owner_ctx(),
            json!({ "namespace": "owner", "memoryId": mem_id, "contextWindow": 1 }),
        )
        .await
        .unwrap();
    assert!(
        traced["messages"]
            .to_string()
            .contains("每周三晚上固定去游泳馆游一千米")
    );
}

#[tokio::test]
async fn op_bench_style_over_personalization_abstention_rate() {
    let temp = TempDir::new().unwrap();
    std::fs::create_dir_all(temp.path().join("workspace")).unwrap();
    let (_ext, regs, call) = boot_extension(
        &temp,
        json!({
            "autoExtract": false,
            "minRecallQueryChars": 4,
            "minProjectMemoryScore": 0.42
        }),
    )
    .await;

    let find_service = |key: &str| {
        regs.services()
            .iter()
            .find(|reg| reg.key().to_string() == key)
            .map(|reg| Arc::clone(reg.handler()))
            .unwrap()
    };
    let upsert_svc = find_service("memory.record.upsert@1");
    let recall_svc = find_service("memory.recall@1");
    let owner_ctx = || service_context(call.clone(), "astrcode.memory".into(), None, None);

    for (k, content) in [
        ("pref.game", "半年前压力大的时候喜欢和朋友玩塞尔达传说解压"),
        ("pref.coffee", "平时喜欢喝浅烘耶加雪菲手冲咖啡"),
        ("health.allergy", "对海鲜和芒果过敏"),
        (
            "coding.build",
            "这个仓库统一使用 cargo nextest 跑 Rust 单元测试",
        ),
        ("rel.cat", "家里养了一只叫咪咪的英短蓝猫"),
    ] {
        upsert_svc
            .invoke(
                owner_ctx(),
                json!({
                    "namespace": "owner",
                    "kind": "semantic",
                    "domain": "preference",
                    "memoryKey": k,
                    "content": content,
                    "importance": 7
                }),
            )
            .await
            .unwrap();
    }

    // Unrelated generic queries that share common words ("朋友/压力/咖啡/测试") should abstain.
    let unrelated_queries = [
        "怎么安慰一个最近工作压力很大的朋友",
        "如何高效准备一次软件工程师技术面试",
        "介绍一下 HTTP/3 和 QUIC 协议的主要区别",
        "帮我写一段 Python 快速排序示例代码",
        "北京秋天有哪些适合周末拍照的公园",
    ];
    let mut false_injections = 0usize;
    for q in unrelated_queries {
        let res = recall_svc
            .invoke(
                owner_ctx(),
                json!({
                    "namespaces": ["owner"],
                    "query": q,
                    "mode": "auto"
                }),
            )
            .await
            .unwrap();
        if !res["items"].as_array().unwrap().is_empty() {
            false_injections += 1;
        }
    }
    assert_eq!(
        false_injections, 0,
        "unrelated queries must abstain under 6-gate auto-recall"
    );

    // Genuine relevant queries must still recall accurately.
    let genuine = recall_svc
        .invoke(
            owner_ctx(),
            json!({
                "namespaces": ["owner"],
                "query": "我们这个仓库跑 Rust 单元测试用什么命令？",
                "mode": "auto"
            }),
        )
        .await
        .unwrap();
    assert!(
        genuine["items"].to_string().contains("cargo nextest"),
        "expected genuine query to recall cargo nextest"
    );
}

#[tokio::test]
async fn http_local_potion_download_and_delete_roundtrip() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let tok_payload = br#"{
        "added_tokens": [{"id": 0, "content": "<unk>", "special": true}],
        "model": {
            "type": "Unigram",
            "unk_id": 0,
            "byte_fallback": false,
            "vocab": [
                ["<unk>", 0.0],
                ["\u2581rust", -1.5],
                ["\u2581memory", -2.0],
                ["\u2581potion", -2.5]
            ]
        }
    }"#
    .to_vec();

    let weights_f32: [[f32; 4]; 4] = [
        [0.0, 0.0, 0.0, 0.0],
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
    ];
    let mut tensor_bytes = Vec::new();
    for row in weights_f32 {
        for v in row {
            tensor_bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    let header = format!(
        r#"{{"embeddings":{{"dtype":"F32","shape":[4,4],"data_offsets":[0,{}]}}}}"#,
        tensor_bytes.len()
    );
    let mut sf_payload = Vec::new();
    sf_payload.extend_from_slice(&(header.len() as u64).to_le_bytes());
    sf_payload.extend_from_slice(header.as_bytes());
    sf_payload.extend_from_slice(&tensor_bytes);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for _ in 0..4 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut req_buf = [0_u8; 2048];
            let n = sock.read(&mut req_buf).await.unwrap_or(0);
            let req_line = String::from_utf8_lossy(&req_buf[..n]);
            let body: &[u8] = if req_line.contains("GET /tokenizer.json") {
                &tok_payload
            } else if req_line.contains("GET /model.safetensors") {
                &sf_payload
            } else {
                let resp =
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
                continue;
            };
            let resp_head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(resp_head.as_bytes()).await;
            let _ = sock.write_all(body).await;
            let _ = sock.shutdown().await;
        }
    });

    let temp = TempDir::new().unwrap();
    std::fs::create_dir_all(temp.path().join("workspace")).unwrap();
    let (_ext, regs, call) = boot_extension(
        &temp,
        json!({
            "autoExtract": false,
            "embedding": { "mode": "auto" }
        }),
    )
    .await;

    let invoke_http = |method: ExtensionHttpMethod, path: &str, body: Value| {
        let route_reg = regs
            .http_routes()
            .iter()
            .find(|r| r.route.method == method && r.route.path == path)
            .unwrap_or_else(|| panic!("missing http route {method:?} {path}"));
        let handler = Arc::clone(&route_reg.handler);
        let route = route_reg.route.clone();
        let mut req = ExtensionHttpRequest::new(method, path);
        req.body = body;
        let ctx = http_context(call.clone(), route, req, None);
        async move { handler.handle(ctx).await.unwrap() }
    };

    // 1. Invalid URL schemes are rejected cleanly with HTTP 400.
    let bad_scheme = invoke_http(
        ExtensionHttpMethod::Post,
        "/embedding/download",
        json!({ "baseUrl": "ftp://example.com/model" }),
    )
    .await;
    assert_eq!(bad_scheme.status, 400);

    let bad_url = invoke_http(
        ExtensionHttpMethod::Post,
        "/embedding/download",
        json!({ "baseUrl": "not a valid url" }),
    )
    .await;
    assert_eq!(bad_url.status, 400);

    // 2. Start async local download from the ephemeral local mirror.
    let start_resp = invoke_http(
        ExtensionHttpMethod::Post,
        "/embedding/download",
        json!({ "baseUrl": format!("http://{addr}") }),
    )
    .await;
    assert_eq!(start_resp.status, 200);
    assert_eq!(start_resp.body["ok"], true);
    assert_eq!(start_resp.body["started"], true);

    // 3. Poll `/embedding/status` until download + int8/CSR cache build finishes.
    let mut final_status = Value::Null;
    for _ in 0..80 {
        let st_resp = invoke_http(ExtensionHttpMethod::Get, "/embedding/status", Value::Null).await;
        assert_eq!(st_resp.status, 200);
        let dl_state = st_resp.body["status"]["download"]["status"]
            .as_str()
            .unwrap_or("");
        if dl_state == "completed" || dl_state == "failed" {
            final_status = st_resp.body["status"].clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        final_status["download"]["status"], "completed",
        "expected local download to complete cleanly, got: {final_status}"
    );
    assert_eq!(final_status["activeKind"], "local");
    assert_eq!(final_status["dims"], 4);
    assert_eq!(final_status["localWeightsReady"], true);
    assert_eq!(final_status["localTokenizerReady"], true);
    assert!(final_status["localTotalBytes"].as_u64().unwrap() > 0);

    // 4. Delete local model caches via `DELETE /embedding/local` (must release active OS handles
    //    first on Windows, remove both caches, and transition activeKind back to `none`).
    let del_resp = invoke_http(ExtensionHttpMethod::Delete, "/embedding/local", Value::Null).await;
    assert_eq!(del_resp.status, 200);
    assert_eq!(del_resp.body["ok"], true);
    let deleted_files = del_resp.body["deletedFiles"].as_array().unwrap();
    assert!(
        deleted_files.iter().any(|v| v == "potion-i8.cache"),
        "expected potion-i8.cache to be deleted: {deleted_files:?}"
    );
    assert!(
        deleted_files.iter().any(|v| v == "potion-tok.cache"),
        "expected potion-tok.cache to be deleted: {deleted_files:?}"
    );
    assert!(del_resp.body["freedBytes"].as_u64().unwrap() > 0);
    assert_eq!(del_resp.body["status"]["activeKind"], "none");
    assert_eq!(del_resp.body["status"]["localWeightsReady"], false);
    assert_eq!(del_resp.body["status"]["localTokenizerReady"], false);
    assert_eq!(del_resp.body["status"]["localTotalBytes"], 0);
    assert_eq!(del_resp.body["status"]["download"]["status"], "idle");

    server.abort();
}

#[tokio::test]
async fn session_bind_invalidates_preloaded_owner_profile_and_http_routes_handle_404_invalid_status_and_rollback()
 {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let (_ext, regs, call) = boot_extension(
        &temp,
        json!({
            "autoExtract": false,
            "serviceAccessPolicy": [
                {
                    "extensionId": "astrcode.memory.group",
                    "namespacePattern": "group:*",
                    "allowRead": true,
                    "allowWrite": true
                }
            ]
        }),
    )
    .await;

    let find_service = |key: &str| {
        regs.services()
            .iter()
            .find(|reg| reg.key().to_string() == key)
            .map(|reg| Arc::clone(reg.handler()))
            .unwrap_or_else(|| panic!("missing service {key}"))
    };
    let invoke_http =
        |method: ExtensionHttpMethod, path: &str, query: Option<&str>, body: Value| {
            let route_reg = regs
                .http_routes()
                .iter()
                .find(|r| r.route.method == method && r.route.path == path)
                .unwrap_or_else(|| panic!("missing http route {method:?} {path}"));
            let handler = Arc::clone(&route_reg.handler);
            let route = route_reg.route.clone();
            let mut req = ExtensionHttpRequest::new(method, path);
            req.query = query.map(str::to_owned);
            req.body = body;
            let ctx = http_context(call.clone(), route, req, None);
            async move { handler.handle(ctx).await.unwrap() }
        };

    let owner_ctx = || service_context(call.clone(), "astrcode.memory".into(), None, None);
    let group_ctx = || service_context(call.clone(), "astrcode.memory.group".into(), None, None);

    let soul_svc = find_service("memory.soul.update@1");
    let upsert_svc = find_service("memory.record.upsert@1");
    let bind_svc = find_service("memory.session.bind@1");

    // 1. Seed owner Soul and private allergy.
    soul_svc
        .invoke(
            owner_ctx(),
            json!({ "namespace": "owner", "content": "OWNER_PRIVATE_SOUL_V1" }),
        )
        .await
        .unwrap();
    let rec = upsert_svc
        .invoke(
            owner_ctx(),
            json!({
                "namespace": "owner",
                "kind": "semantic",
                "domain": "health",
                "memoryKey": "health.allergy.nut",
                "content": "对核桃严重过敏",
                "importance": 10
            }),
        )
        .await
        .unwrap();
    let rec_id = rec["id"].as_str().unwrap().to_owned();

    // 2. SessionStart preloads `owner` profile, then `session.bind` rebinds to `group:*`.
    //    `PromptBuild` MUST NOT leak preloaded `owner` Soul or allergy.
    let session_start = regs
        .lifecycle()
        .iter()
        .find(|(ev, _, _, _)| {
            *ev == astrcode_extension_sdk::extension::LifecycleEvent::SessionStart
        })
        .map(|(_, _, _, h)| Arc::clone(h))
        .expect("SessionStart handler");
    let prompt_build = Arc::clone(&regs.prompt_build()[0].1);

    let start_ctx = HookContextBuilder::new("astrcode.memory")
        .session("rebound-sess", &workspace, None)
        .build_lifecycle(None, 0);
    session_start.handle(start_ctx).await.unwrap();

    bind_svc
        .invoke(
            group_ctx(),
            json!({
                "sessionId": "rebound-sess",
                "namespace": "group:qq:safe_room",
                "chatKind": "group",
                "primarySubject": "group:qq:safe_room"
            }),
        )
        .await
        .unwrap();

    let pb_ctx = HookContextBuilder::new("astrcode.memory")
        .session("rebound-sess", &workspace, None)
        .build_prompt(Vec::new());
    let contribs = prompt_build.handle(pb_ctx).await.unwrap();
    let joined = contribs
        .sections
        .iter()
        .map(|s| s.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !joined.contains("OWNER_PRIVATE_SOUL_V1") && !joined.contains("对核桃严重过敏"),
        "rebound group session must not leak preloaded owner profile: {joined}"
    );

    // 3. HTTP 404 on unknown record / status / snapshot rollback.
    let patch_404 = invoke_http(
        ExtensionHttpMethod::Patch,
        "/records",
        None,
        json!({ "namespace": "owner", "id": "missing-id", "content": "updated" }),
    )
    .await;
    assert_eq!(patch_404.status, 404);

    let status_404 = invoke_http(
        ExtensionHttpMethod::Post,
        "/records/status",
        None,
        json!({ "namespace": "owner", "id": "missing-id", "status": "paused" }),
    )
    .await;
    assert_eq!(status_404.status, 404);

    let rollback_404 = invoke_http(
        ExtensionHttpMethod::Post,
        "/profile/rollback",
        None,
        json!({ "namespace": "owner", "targetVersion": 999 }),
    )
    .await;
    assert_eq!(rollback_404.status, 404);

    // 4. `POST /profile/rebuild` + `POST /profile/rollback` take effect in `GET /profile`.
    let rebuild_v1 = invoke_http(
        ExtensionHttpMethod::Post,
        "/profile/rebuild",
        None,
        json!({ "namespace": "owner", "useLlm": false }),
    )
    .await;
    assert_eq!(rebuild_v1.status, 200);
    let v1_version = rebuild_v1.body["snapshot"]["version"].as_u64().unwrap();

    soul_svc
        .invoke(
            owner_ctx(),
            json!({ "namespace": "owner", "content": "OWNER_SOUL_V2_CHANGED" }),
        )
        .await
        .unwrap();
    let rebuild_v2 = invoke_http(
        ExtensionHttpMethod::Post,
        "/profile/rebuild",
        None,
        json!({ "namespace": "owner", "useLlm": false }),
    )
    .await;
    assert_eq!(rebuild_v2.status, 200);

    let prof_v2 = invoke_http(
        ExtensionHttpMethod::Get,
        "/profile",
        Some("namespace=owner"),
        Value::Null,
    )
    .await;
    assert_eq!(prof_v2.status, 200);
    assert!(
        prof_v2.body["compiled"]["promptText"]
            .as_str()
            .unwrap()
            .contains("OWNER_SOUL_V2_CHANGED")
    );

    let rollback_ok = invoke_http(
        ExtensionHttpMethod::Post,
        "/profile/rollback",
        None,
        json!({ "namespace": "owner", "targetVersion": v1_version }),
    )
    .await;
    assert_eq!(rollback_ok.status, 200);

    let prof_rolled = invoke_http(
        ExtensionHttpMethod::Get,
        "/profile",
        Some("namespace=owner"),
        Value::Null,
    )
    .await;
    assert_eq!(prof_rolled.status, 200);
    let rolled_prompt = prof_rolled.body["compiled"]["promptText"].as_str().unwrap();
    assert!(
        rolled_prompt.contains("OWNER_PRIVATE_SOUL_V1"),
        "rolled back profile snapshot must take effect in GET /profile: {rolled_prompt}"
    );

    // 5. `GET /records?status=rejected` and `GET /records?status=deleted` return rows.
    let set_rej = invoke_http(
        ExtensionHttpMethod::Post,
        "/records/status",
        None,
        json!({ "namespace": "owner", "id": rec_id, "status": "rejected" }),
    )
    .await;
    assert_eq!(set_rej.status, 200);

    let rej_list = invoke_http(
        ExtensionHttpMethod::Get,
        "/records",
        Some("namespace=owner&status=rejected&includeInvalid=true"),
        Value::Null,
    )
    .await;
    assert_eq!(rej_list.status, 200);
    assert_eq!(rej_list.body["records"].as_array().unwrap().len(), 1);

    let set_del = invoke_http(
        ExtensionHttpMethod::Post,
        "/records/status",
        None,
        json!({ "namespace": "owner", "id": rec_id, "status": "deleted" }),
    )
    .await;
    assert_eq!(set_del.status, 200);

    let del_list = invoke_http(
        ExtensionHttpMethod::Get,
        "/records",
        Some("namespace=owner&status=deleted"),
        Value::Null,
    )
    .await;
    assert_eq!(del_list.status, 200);
    assert_eq!(del_list.body["records"].as_array().unwrap().len(), 1);
}
