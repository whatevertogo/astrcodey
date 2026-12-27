use std::{collections::BTreeMap, fs, ops::Deref, path::PathBuf, sync::Arc, time::Duration};

use astrcode_core::{
    config::{
        ContextSettings, EffectiveConfig, ExtensionSettings, LlmSettings, ProviderAuthScheme,
        ProviderWireFormat,
    },
    event::{DurableEvent, DurableEventPayload, LiveEvent, LiveEventPayload},
    llm::{
        LlmContent, LlmEvent, LlmProvider,
        testing::{PendingLlm, ScriptedLlm},
    },
    message_attachment::MAX_ATTACHMENT_CONTENT_BYTES,
    tool::{SessionToolSelection, ToolResult},
    types::{MessageId, SessionId, new_message_id, new_turn_id},
};
use astrcode_extension_sdk::{
    builder::manifest,
    extension::{
        ExtensionCall, ExtensionCapability, ExtensionError, ExtensionHttpHandler,
        ExtensionHttpMethod, ExtensionHttpResponse, ExtensionHttpRoute, ExtensionManifest,
        HttpContext, MAX_EXTENSION_HTTP_BODY_BYTES, Registrar,
    },
};
use astrcode_extensions::{Extension, testing::extension_runner_with_extensions};
use astrcode_protocol::{
    http::{
        CommandCompletionResponse, CommandInvokeResponse, ConfigureSessionToolsResponse,
        ConversationBlockDto, ConversationErrorEnvelopeDto, ConversationItemsPageResponseDto,
        ConversationStateResponseDto, CreateDirectoryResponseDto, CreateSessionResponseDto,
        FetchProfileModelsResponseDto, ListDirectoriesResponseDto, ModelTestResponseDto,
        PromptSubmitResponse, ProviderCatalogResponseDto, RemoveProfileResponseDto,
        SessionListResponseDto, SessionModelResponseDto, SlashCommandListResponseDto,
        ToolSelectionDto, UpsertProfileResponseDto, WorkspaceChangesResponseDto,
        WorkspaceFileDiffResponseDto, WorkspaceFileResponseDto, WorkspaceSearchResponseDto,
        WorkspaceTreeResponseDto, WriteWorkspaceFileResponseDto,
    },
    wire::{ProviderAuthSchemeDto, ProviderWireFormatDto},
};
use astrcode_server::{
    RuntimeEventBus,
    bootstrap::{RuntimeApp, ServerRuntime},
    http::router as app_router,
    test_support::{
        ConfigManager, MAX_PROMPT_TEXT_BYTES, SessionManager, TurnScheduler,
        assemble_server_runtime, bind_config_event_bus_for_test, router_with_event_bus,
        session_started_event_for_test, shutdown_extensions_for_test,
    },
};
use astrcode_storage::{
    SessionEventJournal, SessionPathResolver, SessionStore, in_memory::InMemoryEventStore,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use base64::Engine as _;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

fn router(runtime: Arc<ServerRuntime>) -> Router {
    app_router(RuntimeApp::new(runtime))
}

struct HttpRoutesExtension;

struct HttpRoutesHandler;

#[async_trait::async_trait]
impl ExtensionHttpHandler for HttpRoutesHandler {
    async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        let request = ctx.request();
        Ok(ExtensionHttpResponse::json(
            201,
            json!({
                "pathParams": request.path_params,
                "query": request.query,
                "body": request.body,
            }),
        ))
    }
}

#[async_trait::async_trait]
impl Extension for HttpRoutesExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest("http-routes-test")
            .version("test")
            .description("Server HTTP route test extension")
            .capability(ExtensionCapability::PublicHttp)
            .capability(ExtensionCapability::AuthenticatedHttp)
            .build()
    }

    fn register(&self, registrar: &mut Registrar) {
        registrar.http_route(
            ExtensionHttpRoute::public(ExtensionHttpMethod::Post, "/plugin-probe/{id}"),
            Arc::new(HttpRoutesHandler),
        );
        registrar.http_route(
            ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/protected-probe/{id}"),
            Arc::new(HttpRoutesHandler),
        );
    }
}

fn immediate_llm() -> ScriptedLlm {
    ScriptedLlm::always(vec![
        LlmEvent::ContentDelta {
            delta: "hello from http".into(),
        },
        LlmEvent::Done {
            finish_reason: "stop".into(),
        },
    ])
}

fn summary_llm() -> ScriptedLlm {
    ScriptedLlm::always(vec![
        LlmEvent::ContentDelta {
            delta: r#"<summary>
1. Primary Request and Intent:
   Compacted conversation summary

2. Key Technical Concepts:
   - compact

3. Files and Code Sections:
   - (none)

4. Errors and fixes:
   - (none)

5. Problem Solving:
   compacted

6. All user messages:
   - (none)

7. Pending Tasks:
   - (none)

8. Current Work:
   compact command

9. Optional Next Step:
   - (none)
</summary>"#
                .into(),
        },
        LlmEvent::Done {
            finish_reason: "stop".into(),
        },
    ])
}

#[tokio::test]
async fn cors_allows_supported_tauri_origins_only() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    let preflight = |origin: &'static str| {
        Request::builder()
            .method(Method::OPTIONS)
            .uri("/api/sessions/session-1/stream")
            .header(header::ORIGIN, origin)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .header(
                header::ACCESS_CONTROL_REQUEST_HEADERS,
                "authorization,cache-control",
            )
            .body(Body::empty())
            .unwrap()
    };

    for origin in [
        "tauri://localhost",
        "http://tauri.localhost",
        "https://tauri.localhost",
    ] {
        let response = app.clone().oneshot(preflight(origin)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&origin.parse().unwrap())
        );
    }

    let untrusted = app.oneshot(preflight("https://example.com")).await.unwrap();
    assert_eq!(untrusted.status(), StatusCode::OK);
    assert!(
        untrusted
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );
}

#[tokio::test]
async fn session_tools_are_applied_at_creation_reconfigured_and_validated() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();
    let created: CreateSessionResponseDto = assert_ok_json(
        post_json(
            &app,
            "/api/sessions",
            r#"{"workingDir":".","toolSelection":{"mode":"all","except":[" shell ","shell"]}}"#,
        )
        .await,
    )
    .await;
    let session_id = created.session_id;
    let initial_model = rt
        .event_store()
        .session_read_model(&SessionId::new(&session_id))
        .await
        .unwrap();
    assert_eq!(
        initial_model.identity.tool_selection,
        SessionToolSelection::All {
            except: vec!["shell".into()]
        }
    );

    let uri = format!("/api/sessions/{session_id}/tools");
    let configured: ConfigureSessionToolsResponse = assert_ok_json(
        send_json(
            &app,
            Method::PUT,
            &uri,
            r#"{"selection":{"mode":"only","names":["write"," read ","write"]}}"#,
        )
        .await,
    )
    .await;
    assert_eq!(
        configured.selection,
        ToolSelectionDto::Only {
            names: vec!["read".into(), "write".into()]
        }
    );

    let read_model = rt
        .event_store()
        .session_read_model(&SessionId::new(&session_id))
        .await
        .unwrap();
    assert_eq!(
        read_model.identity.tool_selection,
        SessionToolSelection::Only {
            names: vec!["read".into(), "write".into()]
        }
    );

    let invalid = send_json(
        &app,
        Method::PUT,
        &uri,
        r#"{"selection":{"mode":"all","except":[" "]}}"#,
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn extension_http_routes_allow_only_declared_public_routes() {
    let rt = runtime_with_extensions(
        Arc::new(immediate_llm()),
        vec![Arc::new(HttpRoutesExtension)],
    )
    .await;
    let app = rt.router();

    let public = post_json(
        &app,
        "/plugin-probe/7?mode=public",
        r#"{"source":"public"}"#,
    )
    .await;
    assert_eq!(public.status(), StatusCode::CREATED);

    let protected_path = "/api/extensions/http-routes-test/protected-probe/8";
    let authenticated = post_json(&app, protected_path, r#"{"source":"authenticated"}"#).await;
    assert_eq!(authenticated.status(), StatusCode::CREATED);

    let non_json_protected = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(protected_path)
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::from(r#"{"source":"authenticated"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        non_json_protected.status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );

    let invalid_json = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/plugin-probe/7")
                .body(Body::from("{"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(invalid_json.status(), StatusCode::BAD_REQUEST);

    let oversized = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/plugin-probe/7")
                .body(Body::from(vec![0; MAX_EXTENSION_HTTP_BODY_BYTES + 1]))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let unknown = get_resp(&app, "/not-a-plugin-route").await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn provider_catalog_route_returns_endpoint_presets() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    let catalog: ProviderCatalogResponseDto = get_json(&app, "/api/config/provider-catalog").await;

    let qwen = catalog
        .providers
        .iter()
        .find(|provider| provider.id == "qwen")
        .expect("qwen preset exists");
    assert_eq!(qwen.provider_kind, "qwen");
    assert_eq!(
        qwen.wire_format,
        ProviderWireFormatDto::OpenAiChatCompletions
    );
    assert!(
        qwen.endpoints
            .iter()
            .any(|endpoint| endpoint.base_url.as_deref()
                == Some("https://dashscope.aliyuncs.com/compatible-mode/v1"))
    );
    assert!(!qwen.capabilities.strict_tool_use);

    for provider_id in ["openai", "anthropic"] {
        let provider = catalog
            .providers
            .iter()
            .find(|provider| provider.id == provider_id)
            .expect("strict provider preset exists");
        assert!(provider.capabilities.strict_tool_use);
    }

    let ark = catalog
        .providers
        .iter()
        .find(|provider| provider.id == "ark")
        .expect("ark preset exists");
    assert_eq!(ark.auth_scheme, ProviderAuthSchemeDto::Bearer);
    assert!(
        ark.endpoints
            .iter()
            .any(|endpoint| endpoint.base_url.as_deref()
                == Some("https://ark.cn-beijing.volces.com/api/v3"))
    );

    // Claude 官方 API 默认走 5m 标准缓存（未设置 promptCacheRetention），支持显式切换 1h。
    for retention in [None, Some("1h")] {
        let mut caps = json!({
            "promptCacheKey": false,
            "streamUsage": false,
            "strictToolUse": true
        });
        if let Some(value) = retention {
            caps["promptCacheRetention"] = json!(value);
        }
        let mut body = profile_upsert_body(
            "claude-official",
            "anthropic",
            "https://api.anthropic.com/v1",
            &["claude-sonnet-4-6"],
        );
        body["originalName"] = json!(retention.map(|_| "claude-official"));
        body["wireFormat"] = json!("anthropic_messages");
        body["authScheme"] = json!("x_api_key");
        body["apiKey"] = json!("env:ANTHROPIC_API_KEY");
        body["capabilities"] = caps;

        assert_post_ok(&app, "/api/config/profiles/upsert", body).await;
        let cfg: Value = get_json(&app, "/api/config").await;
        let profile = cfg["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "claude-official")
            .unwrap();
        assert_eq!(
            profile["capabilities"]["promptCacheRetention"].as_str(),
            retention
        );
    }
}

#[tokio::test]
async fn concurrent_config_updates_preserve_both_profiles() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    let mut qwen_body = profile_upsert_body(
        "concurrent-qwen",
        "qwen",
        "https://dashscope.aliyuncs.com/compatible-mode/v1",
        &["qwen3-coder-plus"],
    );
    qwen_body["apiKey"] = json!("env:DASHSCOPE_API_KEY");
    let compat_body = profile_upsert_body(
        "concurrent-compatible",
        "openai-compatible",
        "https://concurrent.example.test/v1",
        &["test-model"],
    );

    let (first, second) = tokio::join!(
        post_json_value(&app, "/api/config/profiles/upsert", qwen_body),
        post_json_value(&app, "/api/config/profiles/upsert", compat_body),
    );
    let first = response_status_and_body(first).await;
    let second = response_status_and_body(second).await;
    assert_eq!(first.0, StatusCode::OK, "first response: {}", first.1);
    assert_eq!(second.0, StatusCode::OK, "second response: {}", second.1);

    let config = rt.config_manager().raw_config_snapshot();
    for expected in ["concurrent-qwen", "concurrent-compatible"] {
        assert!(
            config
                .profiles
                .iter()
                .any(|profile| profile.name == expected),
            "missing profile {expected}"
        );
    }
}

#[tokio::test]
async fn profile_upsert_preserves_submitted_api_key_and_remove_clears_active() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    let mut body = profile_upsert_body(
        "openai-compatible",
        "openai-compatible",
        "https://api.example.test/v1",
        &["custom-model"],
    );
    body["apiKey"] = json!("test-key-from-settings");
    body["activateModelId"] = json!("custom-model");

    let applied: UpsertProfileResponseDto =
        assert_ok_json(post_json_value(&app, "/api/config/profiles/upsert", body).await).await;
    assert_eq!(applied.profile_name, "openai-compatible");
    assert!(applied.activated);

    let config = rt.config_manager().raw_config_snapshot();
    assert_eq!(config.active_profile, "openai-compatible");
    assert_eq!(config.active_model, "custom-model");
    let profile = config
        .profiles
        .iter()
        .find(|profile| profile.name == "openai-compatible")
        .expect("custom provider profile was persisted");
    assert_eq!(profile.base_url, "https://api.example.test/v1");
    assert_eq!(profile.api_key.as_deref(), Some("test-key-from-settings"));

    let mut update_body = profile_upsert_body(
        "openai-compatible",
        "openai-compatible",
        "https://api.changed.example.test/v1",
        &["custom-model"],
    );
    update_body["originalName"] = json!("openai-compatible");
    update_body["activateModelId"] = json!("custom-model");
    assert_post_ok(&app, "/api/config/profiles/upsert", update_body).await;

    let config = rt.config_manager().raw_config_snapshot();
    let profile = config
        .profiles
        .iter()
        .find(|profile| profile.name == "openai-compatible")
        .expect("custom provider profile was persisted");
    assert_eq!(profile.base_url, "https://api.changed.example.test/v1");
    assert_eq!(profile.api_key.as_deref(), Some("test-key-from-settings"));

    let removed: RemoveProfileResponseDto = assert_ok_json(
        post_json_value(
            &app,
            "/api/config/profiles/remove",
            json!({ "profileName": "openai-compatible" }),
        )
        .await,
    )
    .await;
    assert_eq!(removed.removed_profile_name, "openai-compatible");
    assert!(removed.active_profile.is_empty());
    let config = rt.config_manager().raw_config_snapshot();
    assert!(config.active_profile.is_empty());
    assert!(config.active_model.is_empty());
    assert!(
        config
            .profiles
            .iter()
            .all(|profile| profile.name != "openai-compatible")
    );
}

#[tokio::test]
async fn model_options_validation_persistence_and_config_exposure() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    let assert_bad_options = |body: Value, expected_code: &'static str| {
        let app = app.clone();
        async move {
            let resp = post_json_value(&app, "/api/config/model-options", body).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            assert_eq!(json_body::<Value>(resp).await["code"], expected_code);
        }
    };

    assert_bad_options(
        json!({
            "profileName": "nonexistent",
            "modelId": "test",
            "thinking": { "enabled": true, "effort": "high" }
        }),
        "unknown_profile",
    )
    .await;

    assert_post_ok(
        &app,
        "/api/config/profiles/upsert",
        profile_upsert_body(
            "nocap-profile",
            "openai-compatible",
            "https://api.example.com/v1",
            &["gpt-4.1"],
        ),
    )
    .await;

    assert_bad_options(
        json!({
            "profileName": "nocap-profile",
            "modelId": "no-such-model",
            "thinking": { "enabled": true }
        }),
        "unknown_model",
    )
    .await;

    assert_bad_options(
        json!({
            "profileName": "nocap-profile",
            "modelId": "gpt-4.1",
            "thinking": { "enabled": true, "effort": "high" }
        }),
        "no_thinking_capability",
    )
    .await;

    let deepseek_default_model = "deepseek-v4-flash";
    assert_post_ok(
        &app,
        "/api/config/profiles/upsert",
        profile_upsert_body(
            "thinking-test",
            "deepseek",
            "https://api.deepseek.com",
            &[deepseek_default_model],
        ),
    )
    .await;

    assert_post_ok(
        &app,
        "/api/config/model-options",
        json!({
            "profileName": "thinking-test",
            "modelId": deepseek_default_model,
            "thinking": { "enabled": true }
        }),
    )
    .await;

    let config_resp: Value = get_json(&app, "/api/config").await;
    let test_profile = config_resp["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "thinking-test")
        .unwrap();
    let model = &test_profile["models"][0];
    assert_eq!(model["id"], deepseek_default_model);
    assert_eq!(model["modelOptions"]["thinking"]["enabled"], true);
    let cap = &model["thinkingCapability"];
    assert_eq!(cap["allowedEffort"], json!([]));
    assert_eq!(cap["canDisable"], true);
    assert!(
        cap.get("wireMapping").is_none(),
        "provider wire encoding must stay out of the UI contract"
    );

    assert_post_ok(
        &app,
        "/api/config/model-options",
        json!({
            "profileName": "thinking-test",
            "modelId": deepseek_default_model,
            "thinking": { "enabled": false }
        }),
    )
    .await;
    let read_thinking_enabled = || {
        rt.config_manager()
            .raw_config_snapshot()
            .profiles
            .iter()
            .find(|p| p.name == "thinking-test")
            .unwrap()
            .models
            .iter()
            .find(|m| m.id == deepseek_default_model)
            .unwrap()
            .model_options
            .as_ref()
            .and_then(|opts| opts.thinking.as_ref())
            .map(|thinking| thinking.enabled)
    };
    assert_eq!(read_thinking_enabled(), Some(false));

    // Omitting `clearThinking` preserves existing thinking config;
    // explicit `clearThinking: true` resets it to default.
    assert_post_ok(
        &app,
        "/api/config/model-options",
        json!({
            "profileName": "thinking-test",
            "modelId": deepseek_default_model,
            "thinking": null
        }),
    )
    .await;
    assert_eq!(read_thinking_enabled(), Some(false));

    assert_post_ok(
        &app,
        "/api/config/model-options",
        json!({
            "profileName": "thinking-test",
            "modelId": deepseek_default_model,
            "clearThinking": true
        }),
    )
    .await;
    assert!(read_thinking_enabled().is_none());

    let mut o3_body = profile_upsert_body(
        "cannot-disable-test",
        "openai",
        "https://api.openai.com/v1",
        &["o3-mini"],
    );
    o3_body["wireFormat"] = json!("openai_responses");
    assert_post_ok(&app, "/api/config/profiles/upsert", o3_body).await;

    assert_bad_options(
        json!({
            "profileName": "cannot-disable-test",
            "modelId": "o3-mini",
            "thinking": { "enabled": false }
        }),
        "invalid_thinking_config",
    )
    .await;
}

#[tokio::test]
async fn profile_upsert_supports_multiple_models_preserves_options_and_renames() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    // 1. 新增包含多个模型和显式限制参数的 profile，并激活其中一个模型
    let created: UpsertProfileResponseDto = assert_ok_json(
        post_json_value(
            &app,
            "/api/config/profiles/upsert",
            json!({
                "name": "ds-work",
                "providerKind": "deepseek",
                "wireFormat": "openai_chat_completions",
                "authScheme": "bearer",
                "baseUrl": "https://api.deepseek.com/",
                "apiKey": "sk-plain-secret-value",
                "capabilities": {
                    "promptCacheKey": false,
                    "streamUsage": true,
                    "strictToolUse": false
                },
                "models": [
                    { "id": "deepseek-v4-flash", "maxTokens": 8192, "contextLimit": 64000 },
                    { "id": "deepseek-reasoner", "maxTokens": 16384, "contextLimit": 128000 }
                ],
                "activateModelId": "deepseek-v4-flash"
            }),
        )
        .await,
    )
    .await;
    assert!(created.activated);

    // 2. 开启 thinking 后，再单独更新 maxTokens/contextLimit，应保留已有 thinking 配置
    assert_post_ok(
        &app,
        "/api/config/model-options",
        json!({
            "profileName": "ds-work",
            "modelId": "deepseek-v4-flash",
            "thinking": { "enabled": true }
        }),
    )
    .await;
    assert_post_ok(
        &app,
        "/api/config/model-options",
        json!({
            "profileName": "ds-work",
            "modelId": "deepseek-v4-flash",
            "maxTokens": 12288,
            "contextLimit": 131072
        }),
    )
    .await;

    // 3. 明文 key 在 GET /api/config 中绝不返回 apiKeyHint；替换为 env: 引用后返回 hint
    let cfg_before: Value = get_json(&app, "/api/config").await;
    let ds_before = cfg_before["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "ds-work")
        .unwrap();
    assert!(ds_before["apiKeyHint"].is_null());
    assert_eq!(ds_before["capabilities"]["streamUsage"], true);
    assert_eq!(ds_before["models"][0]["maxTokens"], 12288);
    assert_eq!(ds_before["models"][0]["contextLimit"], 131072);
    assert_eq!(
        ds_before["models"][0]["modelOptions"]["thinking"]["enabled"],
        true
    );

    // 4. 重命名当前激活的 profile（省略 apiKey 保留已存密钥），activeProfile 应同步迁移并保留
    //    thinking
    assert_post_ok(
        &app,
        "/api/config/profiles/upsert",
        json!({
            "originalName": "ds-work",
            "name": "ds-renamed",
            "providerKind": "deepseek",
            "wireFormat": "openai_chat_completions",
            "authScheme": "bearer",
            "baseUrl": "https://api.deepseek.com",
            "models": [
                { "id": "deepseek-v4-flash", "maxTokens": 12288, "contextLimit": 131072 },
                { "id": "deepseek-reasoner", "maxTokens": 16384, "contextLimit": 128000 }
            ]
        }),
    )
    .await;

    // 额外创建一个使用 env: 引用（非激活）的 profile 验证 apiKeyHint 展示
    let mut env_profile = profile_upsert_body(
        "ds-env-hint",
        "deepseek",
        "https://api.deepseek.com",
        &["deepseek-v4-flash"],
    );
    env_profile["apiKey"] = json!("env:DEEPSEEK_CUSTOM_KEY");
    assert_post_ok(&app, "/api/config/profiles/upsert", env_profile).await;

    let cfg_renamed: Value = get_json(&app, "/api/config").await;
    assert_eq!(cfg_renamed["activeProfile"], "ds-renamed");
    let ds_after = cfg_renamed["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "ds-renamed")
        .unwrap();
    assert_eq!(
        ds_after["models"][0]["modelOptions"]["thinking"]["enabled"],
        true
    );
    let ds_env = cfg_renamed["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "ds-env-hint")
        .unwrap();
    assert_eq!(ds_env["apiKeyHint"], "env:DEEPSEEK_CUSTOM_KEY");
}

#[tokio::test]
async fn get_and_configure_session_model_roundtrip_and_errors() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    let mut upsert = profile_upsert_body(
        "ds-session",
        "deepseek",
        "https://api.deepseek.com",
        &["deepseek-chat", "deepseek-reasoner"],
    );
    upsert["apiKey"] = json!("sk-session-test");
    upsert["activateModelId"] = json!("deepseek-chat");
    assert_post_ok(&app, "/api/config/profiles/upsert", upsert).await;

    let session_id = create_session(&app).await;
    let model_uri = format!("/api/sessions/{session_id}/model");

    // 默认跟随全局默认
    let initial: SessionModelResponseDto = get_json(&app, &model_uri).await;
    assert_eq!(initial.profile_name, "ds-session");
    assert_eq!(initial.model_id, "deepseek-chat");
    assert!(!initial.is_override);

    // 显式覆盖当前会话模型
    let updated: SessionModelResponseDto = assert_ok_json(
        put_json_value(
            &app,
            &model_uri,
            json!({ "profileName": "ds-session", "modelId": "deepseek-reasoner" }),
        )
        .await,
    )
    .await;
    assert_eq!(updated.profile_name, "ds-session");
    assert_eq!(updated.model_id, "deepseek-reasoner");
    assert!(updated.is_override);

    let fetched: SessionModelResponseDto = get_json(&app, &model_uri).await;
    assert!(fetched.is_override);
    assert_eq!(fetched.model_id, "deepseek-reasoner");

    // 恢复跟随全局默认
    let reset: SessionModelResponseDto =
        assert_ok_json(put_json_value(&app, &model_uri, json!({ "inheritDefault": true })).await)
            .await;
    assert_eq!(reset.model_id, "deepseek-chat");
    assert!(!reset.is_override);

    // 非法模型返回 400
    let invalid = put_json_value(
        &app,
        &model_uri,
        json!({ "profileName": "ds-session", "modelId": "missing-model" }),
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

    // 不存在的会话返回 404
    let missing = put_json_value(
        &app,
        "/api/sessions/nonexistent-session/model",
        json!({ "inheritDefault": true }),
    )
    .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn profile_fetch_models_and_targeted_model_test_work_against_mock_upstream() {
    use axum::{
        Router as AxumRouter,
        routing::{get, post},
    };

    let mock_upstream = AxumRouter::new()
        .route(
            "/v1/models",
            get(|| async {
                axum::Json(json!({
                    "data": [
                        { "id": "gpt-4.1", "owned_by": "openai" },
                        { "id": "o3-mini", "owned_by": "openai" }
                    ]
                }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|| async {
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")],
                    "data: {\"choices\":[{\"delta\":{\"content\":\"pong\"},\"finish_reason\":\"\
                     stop\"}]}\n\ndata: [DONE]\n\n",
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream_task = tokio::spawn(async move {
        axum::serve(listener, mock_upstream).await.unwrap();
    });

    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    let mut upsert = profile_upsert_body(
        "mock-openai",
        "openai-compatible",
        &format!("http://{addr}/v1"),
        &["gpt-4.1"],
    );
    upsert["authScheme"] = json!("none");
    assert_post_ok(&app, "/api/config/profiles/upsert", upsert).await;

    let fetched: FetchProfileModelsResponseDto = assert_ok_json(
        post_json_value(
            &app,
            "/api/config/profiles/fetch-models",
            json!({ "profileName": "mock-openai" }),
        )
        .await,
    )
    .await;
    assert_eq!(fetched.models.len(), 2);
    assert_eq!(fetched.models[0].id, "gpt-4.1");
    assert_eq!(fetched.models[1].id, "o3-mini");

    let test_result: ModelTestResponseDto = assert_ok_json(
        post_json_value(
            &app,
            "/api/models/test",
            json!({ "profileName": "mock-openai", "modelId": "gpt-4.1" }),
        )
        .await,
    )
    .await;
    assert!(
        test_result.success,
        "unexpected failure: {}",
        test_result.message
    );
    assert!(test_result.message.starts_with("ok ("));

    upstream_task.abort();
}

#[tokio::test]
async fn workspace_config_and_projectless_session_creation_work_end_to_end() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    let initial: Value = get_json(&app, "/api/config").await;
    assert_eq!(initial["workspace"]["defaultWithoutProject"], false);
    assert!(initial["workspace"]["configuredDefaultWorkspaceDir"].is_null());
    assert!(
        initial["workspace"]["effectiveDefaultWorkspaceDir"]
            .as_str()
            .is_some_and(|dir| !dir.is_empty())
    );

    // 相对路径与普通文件路径必须被拒绝。
    let invalid_relative = post_json_value(
        &app,
        "/api/config/workspace",
        json!({
            "defaultWithoutProject": true,
            "defaultWorkspaceDir": "relative/workspace"
        }),
    )
    .await;
    assert_eq!(invalid_relative.status(), StatusCode::BAD_REQUEST);

    let temp_root = tempfile::tempdir().unwrap();
    let regular_file = temp_root.path().join("not-a-dir.txt");
    fs::write(&regular_file, "hello").unwrap();
    let invalid_file = post_json_value(
        &app,
        "/api/config/workspace",
        json!({
            "defaultWithoutProject": true,
            "defaultWorkspaceDir": regular_file.to_string_lossy().to_string()
        }),
    )
    .await;
    assert_eq!(invalid_file.status(), StatusCode::BAD_REQUEST);

    // 设置自定义无项目默认目录（尚不存在时自动创建），并开启默认无项目。
    let custom_dir = temp_root.path().join("projectless-space");
    let updated: Value = assert_ok_json(
        post_json_value(
            &app,
            "/api/config/workspace",
            json!({
                "defaultWithoutProject": true,
                "defaultWorkspaceDir": custom_dir.to_string_lossy().to_string()
            }),
        )
        .await,
    )
    .await;
    assert_eq!(updated["success"], true);
    assert_eq!(updated["workspace"]["defaultWithoutProject"], true);
    assert!(custom_dir.is_dir());

    let effective_dir = updated["workspace"]["effectiveDefaultWorkspaceDir"]
        .as_str()
        .unwrap()
        .to_string();

    // 省略 workingDir 时自动落到当前生效的无项目默认目录，空会话标题为「新对话」。
    let created: Value =
        assert_ok_json(post_json_value(&app, "/api/sessions", json!({})).await).await;
    let session_id = created["sessionId"].as_str().unwrap();

    let listed: Value = get_json(&app, "/api/sessions").await;
    let item = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["sessionId"] == session_id)
        .expect("projectless session should appear in session list");
    assert_eq!(item["workingDir"], effective_dir);
    assert_eq!(item["title"], "新对话");

    let state: Value = get_json(
        &app,
        &format!("/api/sessions/{session_id}/conversation/state"),
    )
    .await;
    assert_eq!(state["sessionTitle"], "新对话");

    // 清空 defaultWorkspaceDir 恢复托管默认目录。
    let reset: Value = assert_ok_json(
        post_json_value(
            &app,
            "/api/config/workspace",
            json!({
                "defaultWithoutProject": false,
                "defaultWorkspaceDir": null
            }),
        )
        .await,
    )
    .await;
    assert_eq!(reset["workspace"]["defaultWithoutProject"], false);
    assert!(reset["workspace"]["configuredDefaultWorkspaceDir"].is_null());
    assert_eq!(
        reset["workspace"]["effectiveDefaultWorkspaceDir"],
        reset["workspace"]["managedDefaultWorkspaceDir"]
    );
}

#[tokio::test]
async fn web_search_config_route_persists_deepseek_and_preserves_fetch_settings() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let config_path = rt.config_manager().config_store().path().to_path_buf();
    fs::write(
        &config_path,
        r#"[extensions.astrcode-web-tools.fetch]
cacheTtlSecs = 600
"#,
    )
    .unwrap();
    let app = rt.router();
    assert_eq!(
        post_json(&app, "/api/config/reload", "{}").await.status(),
        StatusCode::OK
    );

    let cfg_uri = "/api/extensions/astrcode-web-tools/config";
    let initial: Value = get_json(&app, cfg_uri).await;
    assert_eq!(initial["provider"], "duckduckgo");
    assert_eq!(initial["defaultMaxResults"], 5);
    assert_eq!(initial["requestTimeoutSecs"], 30);

    for invalid in [
        json!({ "provider": "duckduckgo", "defaultMaxResults": 25 }),
        json!({ "provider": "duckduckgo", "requestTimeoutSecs": 0 }),
    ] {
        assert_eq!(
            post_json_value(&app, cfg_uri, invalid).await.status(),
            StatusCode::BAD_REQUEST
        );
    }

    let save_body: Value = assert_ok_json(
        post_json_value(
            &app,
            cfg_uri,
            json!({
                "provider": "deepseek",
                "deepseekApiKey": "sk-deepseek-search",
                "deepseekApiKeyEnv": "CUSTOM_DEEPSEEK_SEARCH_KEY",
                "defaultMaxResults": 8,
                "requestTimeoutSecs": 45
            }),
        )
        .await,
    )
    .await;
    assert_eq!(save_body["success"], true);
    assert_eq!(save_body["config"]["provider"], "deepseek");
    assert_eq!(save_body["config"]["hasDeepseekApiKey"], true);
    assert!(save_body["config"].get("deepseekApiKey").is_none());

    let updated: Value = get_json(&app, cfg_uri).await;
    assert_eq!(updated["provider"], "deepseek");
    assert_eq!(updated["hasDeepseekApiKey"], true);
    assert_eq!(updated["deepseekApiKeyEnv"], "CUSTOM_DEEPSEEK_SEARCH_KEY");
    assert_eq!(updated["defaultMaxResults"], 8);
    assert_eq!(updated["requestTimeoutSecs"], 45);
    assert!(
        updated.get("deepseekApiKey").is_none(),
        "secret API key must not be echoed in GET {cfg_uri}"
    );

    let raw = rt.config_manager().raw_config_snapshot();
    let web_tools = &raw.extensions.as_ref().unwrap()["astrcode-web-tools"];
    assert_eq!(web_tools["fetch"]["cacheTtlSecs"], 600);
    assert_eq!(web_tools["search"]["provider"], "deepseek");
    assert_eq!(web_tools["search"]["deepseekApiKey"], "sk-deepseek-search");

    // Empty apiKey keeps existing secret; clear flag removes it.
    assert_post_ok(
        &app,
        cfg_uri,
        json!({ "provider": "deepseek", "deepseekApiKeyEnv": "" }),
    )
    .await;
    let raw = rt.config_manager().raw_config_snapshot();
    let search = &raw.extensions.as_ref().unwrap()["astrcode-web-tools"]["search"];
    assert_eq!(search["deepseekApiKey"], "sk-deepseek-search");
    assert!(search.get("deepseekApiKeyEnv").is_none());

    assert_post_ok(
        &app,
        cfg_uri,
        json!({ "provider": "deepseek", "clearDeepseekApiKey": true }),
    )
    .await;
    let raw = rt.config_manager().raw_config_snapshot();
    let search = &raw.extensions.as_ref().unwrap()["astrcode-web-tools"]["search"];
    assert!(search.get("deepseekApiKey").is_none());

    assert_workbench_ui_assets(&app, "astrcode-web-tools").await;
}

#[tokio::test]
async fn memory_extension_config_and_ui_routes_work() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();
    let cfg_uri = "/api/extensions/astrcode.memory/config";

    let mem_initial: Value = get_json(&app, cfg_uri).await;
    assert_eq!(mem_initial["enabled"], false);
    assert_eq!(mem_initial["autoRecallMaxItems"], 3);
    assert_eq!(mem_initial["minProjectMemoryScore"], 0.35);

    for invalid in [
        r#"{"autoRecallMaxItems":0}"#,
        r#"{"autoRecallMaxChars":50}"#,
        r#"{"minProjectMemoryScore":1.5}"#,
        r#"{"unknownField":true}"#,
    ] {
        let resp = post_json(&app, cfg_uri, invalid).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{invalid}");
    }

    let mem_disabled: Value = assert_ok_json(
        post_json(
            &app,
            cfg_uri,
            r#"{"autoRecallMaxItems":5,"autoExtract":false}"#,
        )
        .await,
    )
    .await;
    assert_eq!(mem_disabled["config"]["autoRecallMaxItems"], 5);
    assert_eq!(mem_disabled["config"]["autoExtract"], false);
    assert!(
        mem_disabled["warning"]
            .as_str()
            .is_some_and(|w| w.contains("disabled"))
    );

    let mem_partial: Value = assert_ok_json(
        post_json(
            &app,
            cfg_uri,
            r#"{"enabled":true,"autoRecallMaxChars":1024}"#,
        )
        .await,
    )
    .await;
    assert_eq!(mem_partial["config"]["enabled"], true);
    assert_eq!(mem_partial["config"]["autoRecallMaxItems"], 5);
    assert_eq!(mem_partial["config"]["autoExtract"], false);
    assert_eq!(mem_partial["config"]["autoRecallMaxChars"], 1024);
    assert!(mem_partial.get("warning").is_none());

    assert_workbench_ui_assets(&app, "astrcode.memory").await;
}

#[tokio::test]
async fn channels_extension_http_routes_work_end_to_end_and_survive_hot_reload() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let config_path = root.path().join("config.toml");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(
        &config_path,
        r#"activeProfile = "test"
activeModel = "test-model"

[[profiles]]
name = "test"
providerKind = "openai"
wireFormat = "openai_chat_completions"
authScheme = "none"
baseUrl = "http://127.0.0.1:1"
apiKey = "test-key"

[[profiles.models]]
id = "test-model"
"#,
    )
    .unwrap();

    let runtime = Arc::new(
        astrcode_server::bootstrap::bootstrap_with(astrcode_server::bootstrap::BootstrapOptions {
            config_path: Some(config_path),
            working_dir: Some(workspace),
            event_store: Some(Arc::new(
                astrcode_storage::in_memory::InMemoryEventStore::new(),
            )),
            ..Default::default()
        })
        .await
        .expect("bootstrap_with should succeed"),
    );
    let app = router(Arc::clone(&runtime));
    let cfg_uri = "/api/extensions/astrcode-channels/config";

    // Reject invalid config via extension's `validate_config` (enabled official bot without creds).
    let invalid_resp =
        post_json_value(&app, cfg_uri, json!({ "qqOfficial": { "enabled": true } })).await;
    assert_eq!(invalid_resp.status(), StatusCode::BAD_REQUEST);

    // Reserve an ephemeral free port for the QQ Official webhook listener.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let webhook_port = listener.local_addr().unwrap().port();
    drop(listener);

    let enable_body: Value = assert_ok_json(
        post_json_value(
            &app,
            cfg_uri,
            json!({
                "enabled": true,
                "qqOfficial": {
                    "enabled": true,
                    "mode": "webhook",
                    "appId": "102000777",
                    "clientSecret": "hot-reload-secret-key",
                    "listenHost": "127.0.0.1",
                    "listenPort": webhook_port,
                    "webhookPath": "/qq/webhook"
                }
            }),
        )
        .await,
    )
    .await;
    assert!(enable_body.get("warning").is_none());

    let poll_listening = || {
        let app = app.clone();
        async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
            loop {
                let status: Value =
                    get_json(&app, "/api/extensions/astrcode-channels/status").await;
                if status["qqOfficial"]["state"] == "listening" {
                    return status;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for qqOfficial webhook listener; last status={status}"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    };

    let expected_endpoint = format!("http://127.0.0.1:{webhook_port}/qq/webhook");
    let initial_status = poll_listening().await;
    assert_eq!(
        initial_status["qqOfficial"]["webhookEndpoint"],
        expected_endpoint
    );

    // Hot-reload on the SAME listenPort -> bind_tcp_listener_with_retry recovers cleanly from
    // transient AddrInUse while the retiring generation stops.
    assert_post_ok(
        &app,
        cfg_uri,
        json!({ "qqOfficial": { "allowedUserIds": ["user-open-after-reload"] } }),
    )
    .await;

    let reloaded_status = poll_listening().await;
    assert_eq!(
        reloaded_status["qqOfficial"]["webhookEndpoint"],
        expected_endpoint
    );

    // Confirm the newly reloaded webhook server is actually serving requests on the same port.
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", webhook_port))
        .await
        .expect("reloaded webhook port should accept TCP connections");
    let now_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_secs();
    let body = format!(r#"{{"op":13,"d":{{"plain_token":"reload-probe","event_ts":"{now_ts}"}}}}"#);
    let req = format!(
        "POST /qq/webhook HTTP/1.1\r\nHost: 127.0.0.1:{webhook_port}\r\nContent-Type: \
         application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw_resp = String::new();
    stream.read_to_string(&mut raw_resp).await.unwrap();
    assert!(raw_resp.starts_with("HTTP/1.1 200"));
    assert!(raw_resp.contains("reload-probe"));
    assert!(raw_resp.contains("\"signature\""));

    let sessions: Value = get_json(&app, "/api/extensions/astrcode-channels/sessions").await;
    assert_eq!(sessions["sessions"], json!([]));

    let rejected: Value = get_json(&app, "/api/extensions/astrcode-channels/rejected").await;
    assert_eq!(rejected["rejected"], json!([]));

    // Disable extension so listener is torn down cleanly.
    assert_post_ok(&app, cfg_uri, json!({ "enabled": false })).await;

    let after_disable = get_resp(&app, "/api/extensions/astrcode-channels/status").await;
    assert_eq!(after_disable.status(), StatusCode::NOT_FOUND);

    shutdown_extensions_for_test(&runtime).await;
}

#[tokio::test]
async fn concurrent_prompt_accepts_one_and_queues_one() {
    let rt = runtime(Arc::new(PendingLlm)).await;
    let app = rt.router();
    let session_id = create_session(&app).await;
    let prompt_uri = format!("/api/sessions/{session_id}/prompt");

    let (first, second) = tokio::join!(
        post_json(&app, &prompt_uri, r#"{"text":"first"}"#),
        post_json(&app, &prompt_uri, r#"{"text":"second"}"#),
    );
    let statuses = [first.status(), second.status()];

    // input queuing: one Accepted, one Handled (queued for next turn)
    assert!(statuses.iter().all(|&s| s == StatusCode::OK));

    let bodies = [body_bytes(first).await, body_bytes(second).await];
    let kinds: Vec<&str> = bodies
        .iter()
        .map(|b| {
            let s = String::from_utf8_lossy(b);
            if s.contains("\"accepted\"") {
                "accepted"
            } else if s.contains("\"handled\"") {
                "handled"
            } else {
                "other"
            }
        })
        .collect();

    assert!(
        kinds.contains(&"accepted"),
        "expected one Accepted: {kinds:?}"
    );
    assert!(
        kinds.contains(&"handled"),
        "expected one Handled (queued): {kinds:?}"
    );
}

#[tokio::test]
async fn prompt_route_accepts_valid_attachments_and_rejects_oversized_text() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    let attachment_session_id = create_session(&app).await;
    let accepted = post_json_value(
        &app,
        &format!("/api/sessions/{attachment_session_id}/prompt"),
        json!({
            "text": "",
            "attachments": [{
                "filename": "large.txt",
                "content": "x".repeat(MAX_EXTENSION_HTTP_BODY_BYTES + 1),
                "mediaType": "text/plain"
            }]
        }),
    )
    .await;
    assert_eq!(accepted.status(), StatusCode::OK);

    // 10 MiB 原始图片 Base64 后为线缆上限；编码膨胀不能被误判为超限。
    let image_session_id = create_session(&app).await;
    let image_accepted = post_json_value(
        &app,
        &format!("/api/sessions/{image_session_id}/prompt"),
        json!({
            "text": "describe",
            "attachments": [{
                "filename": "limit.png",
                "content": base64::engine::general_purpose::STANDARD
                    .encode(vec![0_u8; MAX_ATTACHMENT_CONTENT_BYTES]),
                "mediaType": "image/png"
            }]
        }),
    )
    .await;
    assert_eq!(image_accepted.status(), StatusCode::OK);

    let oversized_session_id = create_session(&app).await;
    let response = post_json_value(
        &app,
        &format!("/api/sessions/{oversized_session_id}/prompt"),
        json!({ "text": "x".repeat(MAX_PROMPT_TEXT_BYTES + 1) }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn prompt_route_resizes_large_image_before_persisting_user_message() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();
    let session_id = create_session(&app).await;

    let image = image::RgbaImage::from_pixel(3_000, 2_000, image::Rgba([180, 90, 40, 255]));
    let mut png = Vec::new();
    image
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let response = post_json_value(
        &app,
        &format!("/api/sessions/{session_id}/prompt"),
        json!({
            "text": "describe",
            "attachments": [{
                "filename": "large.png",
                "content": base64::engine::general_purpose::STANDARD.encode(png),
                "mediaType": "image/png"
            }]
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let events = rt
        .event_store()
        .replay_events(&SessionId::new(&session_id))
        .await
        .unwrap();
    let attachments = events
        .iter()
        .find_map(|stored| match &stored.event.payload {
            DurableEventPayload::UserMessage { attachments, .. } => Some(attachments),
            _ => None,
        })
        .expect("prompt must persist a user message");
    assert_eq!(attachments.len(), 1);
    assert!(
        attachments[0].inline_content().is_none(),
        "persisted UserMessage must externalize image bytes instead of storing base64 inline"
    );
    let blob_ref = attachments[0]
        .blob_ref()
        .expect("image attachment must carry a session blob reference");

    let stored_bytes = rt
        .event_store()
        .read_session_blob(&SessionId::new(&session_id), &blob_ref.blob_id)
        .await
        .unwrap();
    assert_eq!(stored_bytes.len() as u64, blob_ref.byte_len);
    let stored = image::load_from_memory(&stored_bytes).unwrap();
    assert!(stored.width() <= 2_048);
    assert!(stored.height() <= 2_048);

    // Direct blob route serves the exact content-addressed bytes.
    let blob_response = get_resp(
        &app,
        &format!("/api/sessions/{session_id}/blobs/{}", blob_ref.blob_id),
    )
    .await;
    assert_eq!(blob_response.status(), StatusCode::OK);
    assert_eq!(
        blob_response
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|value| value.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(body_bytes(blob_response).await, stored_bytes);

    // Invalid blob IDs must be rejected with 400 Bad Request at the HTTP boundary.
    let invalid_blob_response = get_resp(
        &app,
        &format!("/api/sessions/{session_id}/blobs/not-a-valid-blob"),
    )
    .await;
    assert_eq!(invalid_blob_response.status(), StatusCode::BAD_REQUEST);

    // Timeline route hydrates the attachment for Web UI rendering.
    let items_dto: ConversationItemsPageResponseDto = get_json(
        &app,
        &format!("/api/sessions/{session_id}/conversation/items"),
    )
    .await;
    let timeline_attachments = items_dto
        .items
        .iter()
        .find_map(|block| match block {
            ConversationBlockDto::User { attachments, .. } => Some(attachments),
            _ => None,
        })
        .expect("timeline page must contain hydrated user block");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&timeline_attachments[0].content)
            .unwrap(),
        stored_bytes
    );
}

#[tokio::test]
async fn inject_route_writes_mid_turn_user_message() {
    let rt = runtime(Arc::new(PendingLlm)).await;
    let app = rt.router();
    let session_id = create_session(&app).await;

    let prompt_uri = format!("/api/sessions/{session_id}/prompt");
    let inject_uri = format!("/api/sessions/{session_id}/inject");
    let idle_inject = post_json(&app, &inject_uri, r#"{"text":"too early"}"#).await;
    assert_eq!(idle_inject.status(), StatusCode::NOT_FOUND);
    let _first = post_json(&app, &prompt_uri, r#"{"text":"first"}"#).await;

    // 3 MiB padding 超过 axum 默认 2 MiB body limit，确保 inject 路由带上了 prompt 同款上限。
    // 附件本身用 1x1 PNG，避免测试把时间花在图片解码上。
    let body: PromptSubmitResponse = assert_ok_json(
        post_json_value(
            &app,
            &inject_uri,
            json!({
                "text": "steer me",
                "padding": "p".repeat(3 * 1024 * 1024),
                "attachments": [{
                    "filename": "steer.png",
                    "content": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
                    "mediaType": "image/png"
                }]
            }),
        )
        .await,
    )
    .await;
    assert!(matches!(
        body,
        PromptSubmitResponse::Handled { message, .. } if message == "injected into active turn"
    ));

    let events = rt
        .event_store()
        .replay_events(&SessionId::new(&session_id))
        .await
        .unwrap();
    let accepted = events
        .iter()
        .find_map(|stored| match &stored.event.payload {
            DurableEventPayload::UserInputAccepted { input } if input.text == "steer me" => {
                Some(input)
            },
            _ => None,
        })
        .expect("inject must persist UserInputAccepted");
    assert_eq!(accepted.text, "steer me");
    assert_eq!(accepted.attachments.len(), 1);
    assert_eq!(accepted.attachments[0].filename, "steer.png");
    assert_eq!(accepted.attachments[0].media_type, "image/png");
    assert!(accepted.attachments[0].inline_content().is_none());
    assert!(accepted.attachments[0].is_externalized());
}

#[tokio::test]
async fn create_snapshot_then_stream_receives_live_prompt_delta() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();
    let session_id = create_session(&app).await;

    let state: ConversationStateResponseDto = get_json(
        &app,
        &format!("/api/sessions/{session_id}/conversation/state"),
    )
    .await;
    assert_eq!(state.session_id, session_id);
    assert_eq!(state.cursor.value, "0");
    assert!(state.transient_blocks.is_empty());

    let stream_response = get_resp(&app, &format!("/api/sessions/{session_id}/stream")).await;
    let mut stream_body = stream_response.into_body();
    let connected = tokio::time::timeout(Duration::from_secs(1), stream_body.frame())
        .await
        .expect("SSE connection comment should be immediate")
        .expect("SSE body should stay open")
        .unwrap();
    assert_eq!(
        connected.data_ref().map(|data| data.as_ref()),
        Some(&b": connected\n\n"[..])
    );

    let accepted = post_json(
        &app,
        &format!("/api/sessions/{session_id}/prompt"),
        r#"{"text":"hello"}"#,
    )
    .await;
    assert_eq!(accepted.status(), StatusCode::OK);

    let body = read_sse_until(stream_body, r#""phase":"idle""#).await;
    assert!(body.contains("finalizeBlock"));
    assert!(body.contains("conversation"));
    assert!(body.contains("hello"));
    assert!(body.contains("hello from http"));
    assert!(body.contains(r#""status":"complete""#));
    assert!(body.contains(r#""canSubmitPrompt":true"#));
    assert!(body.contains(r#""canRequestCompact":true"#));

    let after: ConversationItemsPageResponseDto = get_json(
        &rt.router(),
        &format!("/api/sessions/{session_id}/conversation/items"),
    )
    .await;
    assert_eq!(after.items.len(), 2);
}

#[tokio::test]
async fn session_routes_distinguish_incompatible_corrupt_and_missing_event_logs() {
    let temp = tempfile::tempdir().unwrap();
    let projects_base = temp.path().join("projects");
    let config_path = temp.path().join("config.toml");
    let repository =
        astrcode_storage::testing::filesystem_session_repository(projects_base.clone());
    let healthy_id = SessionId::new("healthy-session");
    let incompatible_id = SessionId::new("incompatible-session");
    let corrupt_id = SessionId::new("corrupt-session");
    for id in [&healthy_id, &incompatible_id, &corrupt_id] {
        repository
            .create_session(session_started_event_for_test(
                id.clone(),
                ".",
                "mock-model",
            ))
            .await
            .unwrap();
    }

    let session_log = async |id: &SessionId| {
        let dir = repository.session_store_dir(id).await.unwrap().unwrap();
        dir.join(format!("session-{id}.jsonl"))
    };
    let incompatible_log = session_log(&incompatible_id).await;
    let corrupt_log = session_log(&corrupt_id).await;
    drop(repository);
    let current_log = fs::read_to_string(&incompatible_log).unwrap();
    let mut first_record: Value =
        serde_json::from_str(current_log.lines().next().unwrap()).unwrap();
    assert!(
        first_record
            .as_object_mut()
            .unwrap()
            .remove("format_version")
            .is_some()
    );
    fs::write(&incompatible_log, format!("{first_record}\n")).unwrap();
    fs::write(corrupt_log, "not JSON\n").unwrap();

    let app = router(
        runtime_with_event_store(
            Arc::new(immediate_llm()),
            Arc::new(astrcode_storage::testing::filesystem_session_repository(
                projects_base,
            )),
            config_path,
            Vec::new(),
        )
        .await,
    );
    let listing: SessionListResponseDto = get_json(&app, "/api/sessions").await;
    assert_eq!(listing.unsupported_log_count, 1);
    assert_eq!(listing.corrupt_log_count, 1);
    assert_eq!(listing.sessions.len(), 1);
    assert_eq!(listing.sessions[0].session_id, healthy_id.as_str());

    for (id, status, code) in [
        (
            incompatible_id.as_str(),
            StatusCode::CONFLICT,
            "unsupported_session_log_format",
        ),
        (
            corrupt_id.as_str(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "session_log_corrupt",
        ),
        (
            "missing-session",
            StatusCode::NOT_FOUND,
            "session_not_found",
        ),
    ] {
        for suffix in ["/conversation/state", "/conversation/items", "/stream"] {
            let uri = format!("/api/sessions/{id}{suffix}");
            let response = get_resp(&app, &uri).await;
            assert_eq!(response.status(), status, "{uri}");
            let error: ConversationErrorEnvelopeDto = json_body(response).await;
            assert_eq!(error.code, code, "{uri}");
            assert!(!error.message.contains("jsonl"), "{uri}");
        }
    }
}

#[tokio::test]
async fn sessions_route_supports_fts_filters_subagents_and_pagination() {
    use astrcode_core::event::ParentSessionRef;

    let temp = tempfile::tempdir().unwrap();
    let projects_base = temp.path().join("projects");
    let config_path = temp.path().join("config.toml");
    let repository =
        astrcode_storage::testing::filesystem_session_repository(projects_base.clone());

    let root_a = SessionId::new("http-root-a");
    let root_b = SessionId::new("http-root-b");
    let child_a = SessionId::new("http-child-a");
    let corrupt_id = SessionId::new("http-corrupt");

    repository
        .create_session(session_started_event_for_test(
            root_a.clone(),
            "/repo-alpha",
            "claude-opus",
        ))
        .await
        .unwrap();
    repository
        .append_events_and_sync(vec![
            user_msg_event(&root_a, new_message_id(), "设计 SQLite 索引方案"),
            user_msg_event(&root_a, new_message_id(), "后续补充：支持中文检索与分页"),
        ])
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(5)).await;
    repository
        .create_session(session_started_event_for_test(
            root_b.clone(),
            "/repo-beta",
            "gpt-5",
        ))
        .await
        .unwrap();
    repository
        .append_events_and_sync(vec![
            user_msg_event(&root_b, new_message_id(), "修复句柄释放问题"),
            DurableEvent::turn(
                root_b.clone(),
                new_turn_id(),
                DurableEventPayload::TurnStarted,
            ),
        ])
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(5)).await;
    let mut child_started =
        session_started_event_for_test(child_a.clone(), "/repo-alpha", "claude-opus");
    let DurableEventPayload::SessionStarted(started) = &mut child_started.payload else {
        unreachable!("test fixture must contain SessionStarted");
    };
    started.parent = Some(ParentSessionRef {
        session_id: root_a.clone(),
    });
    started.source_extension = Some("subagent".into());
    repository.create_session(child_started).await.unwrap();
    repository
        .append_events_and_sync(vec![user_msg_event(
            &child_a,
            new_message_id(),
            "子任务验证 SQLite 检索",
        )])
        .await
        .unwrap();
    repository
        .create_session(session_started_event_for_test(
            corrupt_id.clone(),
            "/repo-alpha",
            "claude-opus",
        ))
        .await
        .unwrap();
    let corrupt_dir = repository
        .session_store_dir(&corrupt_id)
        .await
        .unwrap()
        .unwrap();
    drop(repository);
    fs::write(
        corrupt_dir.join(format!("session-{corrupt_id}.jsonl")),
        "corrupted json\n",
    )
    .unwrap();

    let app = router(
        runtime_with_event_store(
            Arc::new(immediate_llm()),
            Arc::new(astrcode_storage::testing::filesystem_session_repository(
                projects_base,
            )),
            config_path,
            Vec::new(),
        )
        .await,
    );

    let ids = |listing: &SessionListResponseDto| -> Vec<String> {
        listing
            .sessions
            .iter()
            .map(|item| item.session_id.clone())
            .collect()
    };

    // 默认无参数仅返回根会话（按 updated_at DESC 排序），并上报 totalCount / hasMore /
    // corruptLogCount
    let default_list: SessionListResponseDto = get_json(&app, "/api/sessions").await;
    assert_eq!(default_list.total_count, 2);
    assert!(!default_list.has_more);
    assert_eq!(default_list.corrupt_log_count, 1);
    assert_eq!(ids(&default_list), vec!["http-root-b", "http-root-a"]);

    // 中文 FTS5 trigram 命中非首条消息正文（"中文检索"），且保留坏日志诊断计数
    let chinese_fts: SessionListResponseDto =
        get_json(&app, "/api/sessions?q=%E4%B8%AD%E6%96%87%E6%A3%80%E7%B4%A2").await;
    assert_eq!(chinese_fts.total_count, 1);
    assert!(!chinese_fts.has_more);
    assert_eq!(chinese_fts.corrupt_log_count, 1);
    assert_eq!(ids(&chinese_fts), vec!["http-root-a"]);

    // 中英文多词 AND + includeSubagents=true（"SQLITE 检索"）
    let with_subagents: SessionListResponseDto = get_json(
        &app,
        "/api/sessions?q=SQLITE+%E6%A3%80%E7%B4%A2&includeSubagents=true",
    )
    .await;
    assert_eq!(with_subagents.total_count, 2);
    assert!(!with_subagents.has_more);
    assert_eq!(ids(&with_subagents), vec!["http-child-a", "http-root-a"]);

    // 按父会话 ID 过滤子会话
    let by_parent: SessionListResponseDto =
        get_json(&app, "/api/sessions?parentSessionId=http-root-a").await;
    assert_eq!(by_parent.total_count, 1);
    assert_eq!(ids(&by_parent), vec!["http-child-a"]);

    // 按 workingDir + modelId + phase 组合过滤
    let structured: SessionListResponseDto = get_json(
        &app,
        "/api/sessions?workingDir=%2Frepo-beta&modelId=gpt-5&phase=thinking",
    )
    .await;
    assert_eq!(structured.total_count, 1);
    assert_eq!(ids(&structured), vec!["http-root-b"]);

    // 分页遵循 updated_at DESC 顺序并精确返回 totalCount / hasMore / limit=0
    let page0: SessionListResponseDto = get_json(&app, "/api/sessions?limit=1&offset=0").await;
    let page1: SessionListResponseDto = get_json(&app, "/api/sessions?limit=1&offset=1").await;
    let count_only: SessionListResponseDto = get_json(&app, "/api/sessions?limit=0").await;
    assert_eq!(page0.total_count, 2);
    assert!(page0.has_more);
    assert_eq!(page0.corrupt_log_count, 1);
    assert_eq!(ids(&page0), vec!["http-root-b"]);
    assert_eq!(page1.total_count, 2);
    assert!(!page1.has_more);
    assert_eq!(ids(&page1), vec!["http-root-a"]);
    assert_eq!(count_only.total_count, 2);
    assert!(count_only.has_more);
    assert!(count_only.sessions.is_empty());

    // 非法 phase 参数应返回 400 Bad Request
    let invalid = get_resp(&app, "/api/sessions?phase=not_a_phase").await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn conversation_timeline_pages_history_without_expanding_the_legacy_snapshot_contract() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();
    let session_id = create_session(&app).await;
    let sid = SessionId::new(&session_id);

    for index in 1..=3 {
        append_completed_turn(
            rt.event_store(),
            &sid,
            &format!("user-{index}"),
            &format!("assistant-{index}"),
        )
        .await;
    }

    let state: ConversationStateResponseDto = get_json(
        &app,
        &format!("/api/sessions/{session_id}/conversation/state"),
    )
    .await;
    assert_eq!(state.cursor.value, "12");
    assert!(state.transient_blocks.is_empty());

    let latest: ConversationItemsPageResponseDto = get_json(
        &app,
        &format!("/api/sessions/{session_id}/conversation/items?limit=2"),
    )
    .await;
    assert_eq!(visible_texts(&latest.items), ["user-3", "assistant-3"]);
    assert!(latest.has_older);
    let older_cursor = latest.older_cursor.unwrap().value;

    let older: ConversationItemsPageResponseDto = get_json(
        &app,
        &format!("/api/sessions/{session_id}/conversation/items?limit=2&before={older_cursor}"),
    )
    .await;
    assert_eq!(visible_texts(&older.items), ["user-2", "assistant-2"]);
    assert!(older.has_older);

    let forked: CreateSessionResponseDto =
        assert_ok_json(post_json(&app, &format!("/api/sessions/{session_id}/fork"), "{}").await)
            .await;
    let forked_id = forked.session_id;
    let forked_latest: ConversationItemsPageResponseDto = get_json(
        &app,
        &format!("/api/sessions/{forked_id}/conversation/items?limit=2"),
    )
    .await;
    assert_eq!(
        visible_texts(&forked_latest.items),
        ["user-3", "assistant-3"]
    );
    assert!(forked_latest.has_older);
    let forked_older: ConversationItemsPageResponseDto = get_json(
        &app,
        &format!(
            "/api/sessions/{forked_id}/conversation/items?limit=2&before={}",
            forked_latest.older_cursor.unwrap().value
        ),
    )
    .await;
    assert_eq!(
        visible_texts(&forked_older.items),
        ["user-2", "assistant-2"]
    );
}

fn visible_texts(blocks: &[ConversationBlockDto]) -> Vec<&str> {
    blocks
        .iter()
        .filter_map(|block| match block {
            ConversationBlockDto::User { text, .. }
            | ConversationBlockDto::Assistant { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn replay_keeps_buffered_unfinished_output_and_discards_settled_text() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let (app, events) = rt.router_with_event_bus();
    let session_id = create_session(&app).await;
    let sid = SessionId::from(session_id.clone());

    append_assistant_msg(
        rt.event_store(),
        &sid,
        Some("old-turn"),
        "settled-message",
        "durable answer",
    )
    .await;
    let response = get_resp(&app, &format!("/api/sessions/{session_id}/stream?cursor=0")).await;
    for (turn, payload) in [
        (
            "old-turn",
            LiveEventPayload::AssistantMessageDelta {
                message_id: "settled-message".into(),
                delta: astrcode_core::event::AssistantDelta::Text("stale duplicate".into()),
            },
        ),
        (
            "new-turn",
            LiveEventPayload::AssistantMessageStarted {
                message_id: "unfinished".into(),
            },
        ),
        (
            "new-turn",
            LiveEventPayload::ToolCallPreviewStarted {
                message_id: "unfinished".into(),
                call_id: "runtime-preview".into(),
                tool_name: "read".into(),
            },
        ),
        (
            "new-turn",
            LiveEventPayload::ToolCallArgumentsDelta {
                message_id: "unfinished".into(),
                call_id: "runtime-preview".into(),
                delta: "partial arguments".into(),
            },
        ),
        (
            "new-turn",
            LiveEventPayload::AssistantMessageDelta {
                message_id: "unfinished".into(),
                delta: astrcode_core::event::AssistantDelta::Text("ongoing output".into()),
            },
        ),
    ] {
        events.publish_event(Arc::new(
            LiveEvent::new(sid.clone(), Some(turn.into()), payload).into(),
        ));
    }
    let body = read_sse_until(response.into_body(), "ongoing output").await;
    assert!(body.contains("durable answer"));
    assert!(body.contains("runtime-preview"));
    assert!(body.contains("partial arguments"));
    assert!(!body.contains("stale duplicate"));
}

#[tokio::test]
async fn stream_live_frame_keeps_replay_cursor_until_pending_durable_event_is_sent() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let (app, events) = rt.router_with_event_bus();
    let session_id = create_session(&app).await;
    let sid = SessionId::from(session_id.clone());
    let store = rt.event_store();
    let accepted = store
        .append_event(DurableEvent::session(
            sid.clone(),
            DurableEventPayload::UserInputAccepted {
                input: astrcode_core::user_input::UserInput::text_only("pending"),
            },
        ))
        .await
        .unwrap();

    let response = get_resp(&app, &format!("/api/sessions/{session_id}/stream?cursor=0")).await;
    events.publish_event(Arc::new(
        LiveEvent::turn(
            sid.clone(),
            "active-turn".into(),
            LiveEventPayload::AssistantMessageDelta {
                message_id: "preview".into(),
                delta: astrcode_core::event::AssistantDelta::Text("live preview".into()),
            },
        )
        .into(),
    ));
    let discarded = store
        .append_event(DurableEvent::session(
            sid.clone(),
            DurableEventPayload::UserInputDiscarded {
                accepted_seq: accepted.seq,
                reason: "pending input rejected".into(),
            },
        ))
        .await
        .unwrap();
    events.publish_event(Arc::new(discarded.clone().into()));

    let live = read_sse_until(response.into_body(), "live preview").await;
    assert!(
        live.contains(&format!(r#""cursor":{{"value":"{}"}}"#, accepted.seq)),
        "{live}"
    );
    assert!(!live.contains("pending input rejected"));

    let ended = store
        .append_event(DurableEvent::turn(
            sid,
            "active-turn".into(),
            DurableEventPayload::TurnEnded {
                reason: astrcode_core::event::TurnEndReason::Completed {
                    finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                },
            },
        ))
        .await
        .unwrap();
    let resumed = get_resp(
        &app,
        &format!("/api/sessions/{session_id}/stream?cursor={}", accepted.seq),
    )
    .await;
    let replay = read_sse_until(resumed.into_body(), r#""phase":"idle""#).await;
    let deltas = replay
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|payload| serde_json::from_str::<Value>(payload).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(deltas.len(), 3, "{replay}");
    assert_eq!(
        deltas[0]["delta"]["block"]["message"],
        "pending input rejected"
    );
    assert_eq!(deltas[1]["delta"]["kind"], "clearTransientBlocks");
    assert_eq!(deltas[1]["cursor"]["value"], discarded.seq.to_string());
    assert_eq!(deltas[2]["cursor"]["value"], ended.seq.to_string());
}

#[tokio::test]
async fn stream_preserves_session_deleted_during_replay_drain() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();
    let session_id = create_session(&app).await;
    let sid = SessionId::from(session_id.clone());

    append_user_msg(
        rt.event_store(),
        &sid,
        "missed-message",
        "missed while reconnecting",
    )
    .await;

    let response = get_resp(&app, &format!("/api/sessions/{session_id}/stream?cursor=0")).await;
    let delete_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/sessions/{session_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(delete_resp.status(), StatusCode::NO_CONTENT);

    let bytes = tokio::time::timeout(
        Duration::from_secs(5),
        to_bytes(response.into_body(), 1024 * 1024),
    )
    .await
    .expect("session stream should drain replay and close after deletion")
    .unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(body.contains("missed while reconnecting"), "{body}");
    assert!(body.contains("\"kind\":\"sessionDeleted\""), "{body}");
}

#[tokio::test]
async fn extension_reload_emits_extension_registry_changed_on_global_stream() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    let response = get_resp(&app, "/api/events").await;
    assert_eq!(
        post_json(&app, "/api/extensions/reload", "{}")
            .await
            .status(),
        StatusCode::OK
    );

    let body = read_sse_until(response.into_body(), "extensionRegistryChanged").await;
    assert!(
        body.contains("\"kind\":\"extensionRegistryChanged\""),
        "{body}"
    );
}

#[tokio::test]
async fn global_events_stream_broadcasts_session_lifecycle_and_config_changes() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    let response = get_resp(&app, "/api/events").await;
    assert_eq!(response.status(), StatusCode::OK);

    let session_id = create_session(&app).await;
    assert_eq!(
        put_json_value(
            &app,
            &format!("/api/sessions/{session_id}/model"),
            json!({ "inheritDefault": true }),
        )
        .await
        .status(),
        StatusCode::OK
    );
    let delete_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/sessions/{session_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(delete_resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        post_json(&app, "/api/config/reload", "{}").await.status(),
        StatusCode::OK
    );

    let body = read_sse_until(response.into_body(), "configChanged").await;
    assert!(body.contains("event: runtime"), "{body}");
    assert!(body.contains("\"kind\":\"sessionCreated\""), "{body}");
    assert!(body.contains(&session_id), "{body}");
    assert!(body.contains("\"kind\":\"sessionUpdated\""), "{body}");
    assert!(body.contains("\"modelChanged\":true"), "{body}");
    assert!(body.contains("\"kind\":\"sessionDeleted\""), "{body}");
    assert!(
        body.contains("\"kind\":\"extensionRegistryChanged\""),
        "{body}"
    );
    assert!(body.contains("\"kind\":\"configChanged\""), "{body}");
}

#[tokio::test]
async fn active_session_stream_emits_session_deleted_and_closes_when_deleted() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();
    let session_id = create_session(&app).await;

    let response = get_resp(&app, &format!("/api/sessions/{session_id}/stream?cursor=0")).await;
    assert_eq!(response.status(), StatusCode::OK);

    let delete_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/sessions/{session_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(delete_resp.status(), StatusCode::NO_CONTENT);

    // Stream must emit `sessionDeleted` AND close cleanly instead of hanging open.
    let bytes = tokio::time::timeout(
        Duration::from_secs(5),
        to_bytes(response.into_body(), 1024 * 1024),
    )
    .await
    .expect("session stream should close promptly after deletion")
    .unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(body.contains("\"kind\":\"sessionDeleted\""), "{body}");
}

#[tokio::test]
async fn stream_replays_events_after_snapshot_cursor() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();
    let session_id = create_session(&app).await;
    let sid = SessionId::from(session_id.clone());

    append_user_msg(
        rt.event_store(),
        &sid,
        "snapshot-message",
        "already in snapshot",
    )
    .await;

    let state: ConversationStateResponseDto = get_json(
        &app,
        &format!("/api/sessions/{session_id}/conversation/state"),
    )
    .await;
    let items: ConversationItemsPageResponseDto = get_json(
        &app,
        &format!("/api/sessions/{session_id}/conversation/items"),
    )
    .await;
    assert_eq!(items.items.len(), 1);

    append_user_msg(
        rt.event_store(),
        &sid,
        "missed-message",
        "missed while connecting stream",
    )
    .await;
    append_assistant_msg(
        rt.event_store(),
        &sid,
        None,
        "missed-assistant",
        "completed response after snapshot",
    )
    .await;

    let response = get_resp(
        &app,
        &format!(
            "/api/sessions/{session_id}/stream?cursor={}",
            state.cursor.value
        ),
    )
    .await;
    let body = read_sse_until(response.into_body(), "completed response after snapshot").await;
    assert!(body.contains("missed-message"));
    assert!(body.contains("completed response after snapshot"));
    assert!(!body.contains("already in snapshot"));
}

#[tokio::test]
async fn snapshot_and_replay_preserve_durable_errors() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();
    let session_id = create_session(&app).await;
    let sid = SessionId::from(session_id.clone());

    append_user_msg(rt.event_store(), &sid, "before-failure", "before failure").await;
    let before: ConversationStateResponseDto = get_json(
        &app,
        &format!("/api/sessions/{session_id}/conversation/state"),
    )
    .await;

    rt.event_store()
        .append_event(DurableEvent::new(
            sid.clone(),
            None,
            DurableEventPayload::ErrorOccurred {
                code: -32603,
                message: "provider rejected the selected model".into(),
                recoverable: false,
            },
        ))
        .await
        .unwrap();
    append_user_msg(
        rt.event_store(),
        &sid,
        "after-failure",
        "retry after failure",
    )
    .await;
    rt.event_store()
        .append_event(DurableEvent::new(
            sid,
            None,
            DurableEventPayload::TurnEnded {
                reason: astrcode_core::event::TurnEndReason::Failed {
                    error: "test failure".into(),
                },
            },
        ))
        .await
        .unwrap();

    let replay = get_resp(
        &app,
        &format!(
            "/api/sessions/{session_id}/stream?cursor={}",
            before.cursor.value
        ),
    )
    .await;
    let replay_body = read_sse_until(replay.into_body(), "retry after failure").await;
    assert!(replay_body.contains(r#""kind":"error""#));
    assert!(
        replay_body.find("provider rejected").unwrap()
            < replay_body.find("retry after failure").unwrap()
    );

    let latest_state: ConversationStateResponseDto = get_json(
        &app,
        &format!("/api/sessions/{session_id}/conversation/state"),
    )
    .await;
    assert!(
        latest_state.cursor.value.parse::<u64>().unwrap()
            > before.cursor.value.parse::<u64>().unwrap()
    );
    let latest_items: ConversationItemsPageResponseDto = get_json(
        &app,
        &format!("/api/sessions/{session_id}/conversation/items"),
    )
    .await;
    assert!(matches!(
        latest_items.items.as_slice(),
        [
            ConversationBlockDto::User { text: before, .. },
            ConversationBlockDto::Error { message, .. },
            ConversationBlockDto::User { text: after, .. }
        ] if before == "before failure"
            && message == "provider rejected the selected model"
            && after == "retry after failure"
    ));
}

#[tokio::test]
async fn stream_invalid_cursors_request_rehydrate_and_close() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();
    let session_id = create_session(&app).await;

    for cursor in ["invalid", "999999"] {
        let response = get_resp(
            &app,
            &format!("/api/sessions/{session_id}/stream?cursor={cursor}"),
        )
        .await;
        let body = tokio::time::timeout(
            Duration::from_secs(1),
            to_bytes(response.into_body(), 64 * 1024),
        )
        .await
        .expect("rehydrate stream should close")
        .unwrap();
        assert!(
            std::str::from_utf8(&body)
                .unwrap()
                .contains("rehydrateRequired")
        );
    }
}

#[tokio::test]
async fn stream_replay_over_limit_requests_rehydrate_and_closes() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();
    let session_id = create_session(&app).await;
    let sid = SessionId::from(session_id.clone());

    for _ in 0..=1_000 {
        rt.event_store()
            .append_event(DurableEvent::new(
                sid.clone(),
                None,
                DurableEventPayload::TurnStarted,
            ))
            .await
            .unwrap();
    }

    let response = get_resp(&app, &format!("/api/sessions/{session_id}/stream?cursor=0")).await;
    let body = tokio::time::timeout(
        Duration::from_secs(1),
        to_bytes(response.into_body(), 64 * 1024),
    )
    .await
    .expect("over-limit replay stream should close")
    .unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("rehydrateRequired")
    );
}

#[tokio::test]
async fn stream_ignores_events_from_other_sessions() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();
    let session_a = create_session(&app).await;
    let session_b = create_session(&app).await;

    let response = get_resp(&app, &format!("/api/sessions/{session_a}/stream")).await;

    assert_eq!(
        post_json(
            &app,
            &format!("/api/sessions/{session_b}/prompt"),
            r#"{"text":"from session b"}"#,
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        post_json(
            &app,
            &format!("/api/sessions/{session_a}/prompt"),
            r#"{"text":"from session a"}"#,
        )
        .await
        .status(),
        StatusCode::OK
    );

    let body = read_sse_until(response.into_body(), "from session a").await;
    assert!(body.contains("from session a"));
    assert!(!body.contains("from session b"));
}

#[tokio::test]
async fn stream_projects_tracked_child_events_to_parent_stream() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let (app, events) = rt.router_with_event_bus();
    let session_id = create_session(&app).await;
    let parent_sid = SessionId::from(session_id.clone());
    let child_sid = SessionId::from(format!("{session_id}-child"));
    let child_id = child_sid.to_string();

    rt.event_store()
        .append_event(DurableEvent::new(
            parent_sid,
            None,
            DurableEventPayload::AgentSessionSpawned {
                child_session_id: child_sid.clone(),
                agent_name: "worker".into(),
                task: "check fanout routing".into(),
                tool_selection: None,
                tool_call_id: Some("child-call".into()),
            },
        ))
        .await
        .unwrap();

    let response = get_resp(&app, &format!("/api/sessions/{session_id}/stream")).await;

    events.publish_event(Arc::new(
        LiveEvent::new(
            child_sid.clone(),
            None,
            LiveEventPayload::AssistantMessageStarted {
                message_id: "child-message".into(),
            },
        )
        .into(),
    ));
    events.publish_event(Arc::new(
        LiveEvent::new(
            child_sid,
            None,
            LiveEventPayload::AssistantMessageDelta {
                message_id: "child-message".into(),
                delta: astrcode_core::event::AssistantDelta::Text(
                    "child live text must not leak".into(),
                ),
            },
        )
        .into(),
    ));

    let body = read_sse_until(response.into_body(), "agentSessionUpdated").await;
    assert!(body.contains("agentSessionUpdated"));
    assert!(body.contains(&child_id));
    assert!(!body.contains("child live text must not leak"));
}

#[tokio::test]
async fn command_routes_list_invoke_and_complete() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    let draft_commands: SlashCommandListResponseDto = get_json(&app, "/api/commands").await;
    assert!(draft_commands.commands.iter().any(|c| c.name == "compact"));
    assert!(draft_commands.commands.iter().any(|c| c.name == "mode"));
    assert_eq!(
        get_resp(&app, "/api/commands?workingDir=relative/path")
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );

    let session_id = create_session(&app).await;

    let body: SlashCommandListResponseDto =
        get_json(&app, &format!("/api/sessions/{session_id}/commands")).await;

    let compact = body
        .commands
        .iter()
        .find(|command| command.name == "compact")
        .expect("compact command");
    assert_eq!(compact.extension_id, "host");
    assert!(!compact.needs_argument);
    assert!(compact.requires_idle);
    assert!(!compact.argument_completions);

    let recap = body
        .commands
        .iter()
        .find(|command| command.name == "recap")
        .expect("recap command");
    assert_eq!(recap.extension_id, "host");
    assert!(recap.requires_idle);

    let mode_cmd = body
        .commands
        .iter()
        .find(|command| command.name == "mode")
        .expect("mode extension command");
    assert_eq!(mode_cmd.extension_id, "astrcode-mode");

    let shift_tab = body
        .keybindings
        .iter()
        .find(|kb| kb.command == "mode")
        .expect("shift+tab mode keybinding");
    assert_eq!(shift_tab.key, "shift+tab");

    let response: CommandInvokeResponse = assert_ok_json(
        post_json(
            &app,
            &format!("/api/sessions/{session_id}/commands/mode"),
            r#"{"arguments":""}"#,
        )
        .await,
    )
    .await;
    match response {
        CommandInvokeResponse::Handled { message, .. } => assert!(message.is_empty()),
        other => panic!("expected silent handled mode toggle, got {other:?}"),
    }

    let completion: CommandCompletionResponse = assert_ok_json(
        post_json(
            &app,
            &format!("/api/sessions/{session_id}/commands/mode/complete"),
            r#"{"argument":"","cursor":0}"#,
        )
        .await,
    )
    .await;
    assert!(completion.items.is_empty());
    assert!(!completion.truncated);
}

#[tokio::test]
async fn prompt_route_compact_returns_handled_and_rewrites_transcript() {
    let rt = runtime(Arc::new(summary_llm())).await;
    let app = rt.router();
    let session_id = create_session(&app).await;
    let sid = SessionId::from(session_id.clone());

    for text in ["one", "two", "three"] {
        append_user_msg(rt.event_store(), &sid, new_message_id(), text).await;
        append_assistant_msg(
            rt.event_store(),
            &sid,
            None,
            new_message_id(),
            format!("answer {text}"),
        )
        .await;
    }

    let body: PromptSubmitResponse = assert_ok_json(
        post_json(
            &app,
            &format!("/api/sessions/{session_id}/prompt"),
            r#"{"text":"/compact"}"#,
        )
        .await,
    )
    .await;
    assert!(matches!(body, PromptSubmitResponse::Handled { .. }));

    let state = rt.event_store().session_read_model(&sid).await.unwrap();
    assert!(state.model_context.compactions.iter().any(|compaction| {
        compaction.trigger == "manual_command" && !compaction.summary.is_empty()
    }));
    assert!(!state.model_context.messages.iter().any(|message| {
        message
            .message
            .content
            .iter()
            .any(|content| matches!(content, LlmContent::Text { text } if text == "/compact"))
    }));
}

#[tokio::test]
async fn compact_route_returns_same_session_and_hydrates_post_compact_context() {
    // bundled set(含 astrcode-coding)已由 runtime helper 经 source generation 加载。
    let rt = runtime(Arc::new(summary_llm())).await;
    let app = rt.router();
    let fixture_dir = tempfile::tempdir().unwrap();
    let session_id = create_session_in(&app, &fixture_dir.path().to_string_lossy()).await;
    let sid = SessionId::from(session_id.clone());
    let read_fixture = "post-compact-read-fixture.txt";
    fs::write(
        fixture_dir.path().join(read_fixture),
        "pub fn compact_restore_fixture() {}",
    )
    .unwrap();

    rt.event_store()
        .append_events(vec![
            DurableEvent::new(
                sid.clone(),
                None,
                DurableEventPayload::ToolCallRequested {
                    provider_call_id: "read-call-1".to_owned(),
                    call_id: "read-call-1".into(),
                    tool_name: "read".into(),
                    arguments: json!({ "path": read_fixture }).to_string(),
                },
            ),
            DurableEvent::new(
                sid.clone(),
                None,
                DurableEventPayload::ToolCallSettled {
                    call_id: "read-call-1".into(),
                    result: ToolResult {
                        content: "pub fn compact_restore_fixture() {}".into(),
                        is_error: false,
                        error: None,
                        metadata: BTreeMap::new(),
                        duration_ms: None,
                    },
                    outcome: astrcode_core::event::ToolCallOutcome::Completed,
                },
            ),
        ])
        .await
        .unwrap();

    for text in ["one", "two", "three"] {
        append_user_msg(rt.event_store(), &sid, new_message_id(), text).await;
        append_assistant_msg(
            rt.event_store(),
            &sid,
            None,
            new_message_id(),
            format!("answer {text}"),
        )
        .await;
    }

    let body: CommandInvokeResponse = assert_ok_json(
        post_json(
            &app,
            &format!("/api/sessions/{session_id}/commands/compact"),
            r#"{}"#,
        )
        .await,
    )
    .await;
    assert!(
        matches!(body, CommandInvokeResponse::Handled { .. }),
        "compact slash command should complete synchronously, got {body:?}"
    );

    let state = rt.event_store().session_read_model(&sid).await.unwrap();
    let restored_context = LlmContent::join_text(
        state
            .model_context
            .messages
            .iter()
            .flat_map(|message| &message.message.content),
        "\n",
    );
    assert!(restored_context.contains("<post_compact_context>"));
    assert!(restored_context.contains(read_fixture));
    assert!(restored_context.contains("compact_restore_fixture"));

    let state_dto: ConversationStateResponseDto = get_json(
        &app,
        &format!("/api/sessions/{session_id}/conversation/state"),
    )
    .await;
    assert_eq!(state_dto.session_id, session_id);
    assert_eq!(state_dto.cursor.value, state.cursor());
}

fn encode_query_component(raw: &str) -> String {
    raw.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(b).to_string()
            },
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[tokio::test]
async fn filesystem_directory_routes_list_create_and_validate_paths() {
    let rt = runtime(Arc::new(ScriptedLlm::new(vec![]))).await;
    let app = rt.router();
    let temp = tempfile::tempdir().unwrap();
    let encoded_root = encode_query_component(&temp.path().to_string_lossy());

    let initial: ListDirectoriesResponseDto =
        get_json(&app, &format!("/api/fs/directories?path={encoded_root}")).await;
    assert!(initial.entries.is_empty());
    assert!(!initial.roots.is_empty());

    let created: CreateDirectoryResponseDto = assert_ok_json(
        post_json_value(
            &app,
            "/api/fs/directories",
            json!({ "parentPath": &initial.current_path, "name": "astrcode-demo" }),
        )
        .await,
    )
    .await;
    assert_eq!(created.name, "astrcode-demo");
    assert!(temp.path().join("astrcode-demo").is_dir());

    let invalid = post_json_value(
        &app,
        "/api/fs/directories",
        json!({ "parentPath": &initial.current_path, "name": "../bad" }),
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn workbench_ui_kit_assets_and_extension_config_routes_work() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    for (uri, expected_ct) in [
        ("/api/ui-kit/astrcode-ui.css", "text/css"),
        ("/api/ui-kit/astrcode-bridge.js", "application/javascript"),
    ] {
        let resp = get_resp(&app, uri).await;
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        assert!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .contains(expected_ct),
            "{uri}"
        );
    }

    let cfg: Value = get_json(&app, "/api/extensions/astrcode-coding/config").await;
    assert_eq!(cfg["enabled"], true);

    assert_workbench_ui_assets(&app, "astrcode-coding").await;

    let traversal = get_resp(&app, "/api/extensions/astrcode-coding/ui/../secret").await;
    assert!(matches!(
        traversal.status(),
        StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND
    ));
}

async fn send_json(
    app: &Router,
    method: Method,
    uri: &str,
    body: impl Into<Body>,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.into())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn post_json(app: &Router, uri: &str, body: impl Into<Body>) -> axum::response::Response {
    send_json(app, Method::POST, uri, body).await
}

async fn post_json_value(app: &Router, uri: &str, body: Value) -> axum::response::Response {
    send_json(app, Method::POST, uri, body.to_string()).await
}

async fn assert_post_ok(app: &Router, uri: &str, body: Value) {
    let (status, text) = response_status_and_body(post_json_value(app, uri, body).await).await;
    assert_eq!(status, StatusCode::OK, "POST {uri} failed: {text}");
}

async fn put_json_value(app: &Router, uri: &str, body: Value) -> axum::response::Response {
    send_json(app, Method::PUT, uri, body.to_string()).await
}

async fn get_resp(app: &Router, uri: &str) -> axum::response::Response {
    get_with_headers(app, uri, &[]).await
}

async fn get_with_headers(
    app: &Router,
    uri: &str,
    headers: &[(&str, &str)],
) -> axum::response::Response {
    let mut builder = Request::builder().method(Method::GET).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    app.clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn body_bytes(response: axum::response::Response) -> Vec<u8> {
    to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap()
        .to_vec()
}

async fn response_status_and_body(response: axum::response::Response) -> (StatusCode, String) {
    let status = response.status();
    let body = String::from_utf8_lossy(&body_bytes(response).await).into_owned();
    (status, body)
}

async fn json_body<T: serde::de::DeserializeOwned>(response: axum::response::Response) -> T {
    serde_json::from_slice(&body_bytes(response).await).unwrap()
}

async fn assert_ok_json<T: serde::de::DeserializeOwned>(response: axum::response::Response) -> T {
    let status = response.status();
    let bytes = body_bytes(response).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "unexpected status {status}: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

async fn get_json<T: serde::de::DeserializeOwned>(app: &Router, uri: &str) -> T {
    assert_ok_json(get_resp(app, uri).await).await
}

async fn create_session(app: &Router) -> String {
    create_session_in(app, ".").await
}

async fn create_session_in(app: &Router, dir: &str) -> String {
    assert_ok_json::<CreateSessionResponseDto>(
        post_json_value(app, "/api/sessions", json!({ "workingDir": dir })).await,
    )
    .await
    .session_id
}

fn profile_upsert_body(name: &str, provider_kind: &str, base_url: &str, models: &[&str]) -> Value {
    json!({
        "name": name,
        "providerKind": provider_kind,
        "wireFormat": "openai_chat_completions",
        "authScheme": "bearer",
        "baseUrl": base_url,
        "models": models.iter().map(|id| json!({ "id": id })).collect::<Vec<_>>(),
    })
}

async fn assert_workbench_ui_assets(app: &Router, ext_id: &str) {
    let html = get_resp(app, &format!("/api/extensions/{ext_id}/ui/index.html")).await;
    assert_eq!(html.status(), StatusCode::OK);
    let csp = html
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("connect-src 'none'"));
    assert!(csp.contains("/api/ui-kit/"));
    assert!(csp.contains(&format!("/api/extensions/{ext_id}/ui/")));

    let js = get_resp(app, &format!("/api/extensions/{ext_id}/ui/app.js")).await;
    assert_eq!(js.status(), StatusCode::OK);
}

fn user_msg_event(
    sid: &SessionId,
    message_id: impl Into<MessageId>,
    text: impl Into<String>,
) -> DurableEvent {
    DurableEvent::new(
        sid.clone(),
        None,
        DurableEventPayload::UserMessage {
            message_id: message_id.into(),
            text: text.into(),
            attachments: Vec::new(),
            accepted_seq: None,
        },
    )
}

async fn append_user_msg(
    store: &Arc<dyn SessionStore>,
    sid: &SessionId,
    message_id: impl Into<MessageId>,
    text: impl Into<String>,
) {
    store
        .append_event(user_msg_event(sid, message_id, text))
        .await
        .unwrap();
}

async fn append_assistant_msg(
    store: &Arc<dyn SessionStore>,
    sid: &SessionId,
    turn_id: Option<&str>,
    message_id: impl Into<MessageId>,
    text: impl Into<String>,
) {
    store
        .append_event(DurableEvent::new(
            sid.clone(),
            turn_id.map(Into::into),
            DurableEventPayload::AssistantMessage {
                message_id: message_id.into(),
                text: text.into(),
                reasoning_content: None,
                thinking_blocks: Vec::new(),
                outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
            },
        ))
        .await
        .unwrap();
}

async fn append_completed_turn(
    store: &Arc<dyn SessionStore>,
    sid: &SessionId,
    user_text: &str,
    assistant_text: &str,
) {
    let turn_id = new_turn_id();
    store
        .append_events(vec![
            DurableEvent::turn(
                sid.clone(),
                turn_id.clone(),
                DurableEventPayload::TurnStarted,
            ),
            DurableEvent::turn(
                sid.clone(),
                turn_id.clone(),
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: user_text.into(),
                    attachments: Vec::new(),
                    accepted_seq: None,
                },
            ),
            DurableEvent::turn(
                sid.clone(),
                turn_id.clone(),
                DurableEventPayload::AssistantMessage {
                    message_id: new_message_id(),
                    text: assistant_text.into(),
                    reasoning_content: None,
                    thinking_blocks: Vec::new(),
                    outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
                },
            ),
            DurableEvent::turn(
                sid.clone(),
                turn_id,
                DurableEventPayload::TurnEnded {
                    reason: astrcode_core::event::TurnEndReason::Completed {
                        finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                    },
                },
            ),
        ])
        .await
        .unwrap();
}

async fn read_sse_until(mut body: Body, needle: &str) -> String {
    let deadline = tokio::time::sleep(Duration::from_secs(2));
    tokio::pin!(deadline);
    let mut collected = String::new();

    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for SSE payload containing {needle}; collected: {collected}"),
            frame = body.frame() => {
                let frame = frame.expect("sse body should stay open").unwrap();
                let Some(chunk) = frame.data_ref() else {
                    continue;
                };
                collected.push_str(std::str::from_utf8(chunk).unwrap());
                if collected.contains(needle) {
                    return collected;
                }
            },
        }
    }
}

struct TestRuntime {
    runtime: Arc<ServerRuntime>,
    _temp_dir: tempfile::TempDir,
}

impl TestRuntime {
    fn arc(&self) -> Arc<ServerRuntime> {
        Arc::clone(&self.runtime)
    }

    fn router(&self) -> Router {
        app_router(RuntimeApp::new(self.arc()))
    }

    fn router_with_event_bus(&self) -> (Router, Arc<RuntimeEventBus>) {
        router_with_event_bus(RuntimeApp::new(self.arc()))
    }

    fn server_app(&self) -> Arc<RuntimeApp> {
        RuntimeApp::new(self.arc())
    }
}

impl Deref for TestRuntime {
    type Target = ServerRuntime;

    fn deref(&self) -> &Self::Target {
        &self.runtime
    }
}

async fn runtime(llm_provider: Arc<dyn LlmProvider>) -> TestRuntime {
    runtime_with_extensions(llm_provider, Vec::new()).await
}

async fn runtime_with_extensions(
    llm_provider: Arc<dyn LlmProvider>,
    extensions: Vec<Arc<dyn Extension>>,
) -> TestRuntime {
    let temp_dir = tempfile::tempdir().unwrap();
    let root = temp_dir.path().to_path_buf();
    let config_path = root.join("config.toml");
    let event_store: Arc<dyn SessionStore> =
        Arc::new(InMemoryEventStore::with_session_root_dir(root));
    let runtime =
        runtime_with_event_store(llm_provider, event_store, config_path, extensions).await;
    TestRuntime {
        runtime,
        _temp_dir: temp_dir,
    }
}

fn mock_llm_settings() -> LlmSettings {
    LlmSettings {
        provider_kind: "mock".into(),
        base_url: String::new(),
        api_key: String::new(),
        wire_format: ProviderWireFormat::OpenAiChatCompletions,
        auth_scheme: ProviderAuthScheme::Bearer,
        model_id: "mock-model".into(),
        max_tokens: 1024,
        context_limit: 1024,
        connect_timeout_secs: 1,
        read_timeout_secs: 1,
        max_retries: 0,
        retry_base_delay_ms: 0,
        supports_prompt_cache_key: false,
        supports_stream_usage: false,
        supports_strict_tool_use: false,
        prompt_cache_retention: None,
        thinking: Default::default(),
        thinking_capability: None,
        thinking_configured: false,
    }
}

async fn runtime_with_event_store(
    llm_provider: Arc<dyn LlmProvider>,
    event_store: Arc<dyn SessionStore>,
    config_path: PathBuf,
    extensions: Vec<Arc<dyn Extension>>,
) -> Arc<ServerRuntime> {
    let effective = EffectiveConfig {
        llm: mock_llm_settings(),
        context: ContextSettings {
            auto_compact_enabled: true,
            predictive_compact_enabled: false,
            compact_threshold_percent: 83.5,
            compact_max_retry_attempts: 3,
            compact_max_output_tokens: 20_000,
            compact_keep_recent_turns: None,
            predictive_compact_baseline_growth_tokens: 15_000,
            compact_circuit_breaker_threshold: 3,
            compact_circuit_breaker_cooldown_secs: 60,
            post_compact_max_files: 5,
            post_compact_token_budget: 50_000,
            post_compact_max_tokens_per_file: 5_000,
        },
        agent: astrcode_core::config::AgentSettings::default(),
        workspace: Default::default(),
        permissions: Default::default(),
        sandbox: Default::default(),
        extensions: ExtensionSettings::default(),
    };
    // 测试自定义扩展随 runner 一次性装配;bundled extensions(含 astrcode-mode)
    // 与生产 bootstrap 一样经 source generation 加载——若以 Direct 起源预注册,
    // 后续 config update 的 source reconcile 会与同名 Direct 实例冲突。
    let extension_runner =
        extension_runner_with_extensions(Duration::from_secs(1), None, extensions)
            .await
            .unwrap();
    let capabilities = astrcode_server::test_support::assemble_session_runtime_services_for_test(
        llm_provider.clone(),
        effective.clone(),
        extension_runner.clone(),
    );
    astrcode_server::test_support::bind_extension_host_router_for_test(
        &extension_runner,
        &capabilities,
        event_store.clone(),
        &std::env::temp_dir(),
    );
    let config = Arc::new(ConfigManager::new(
        Arc::new(astrcode_storage::config_store::FileConfigStore::new(
            config_path,
        )),
        astrcode_core::config::Config::default(),
        Arc::clone(&extension_runner),
        Arc::clone(&capabilities),
        PathBuf::from("."),
    ));
    let session_manager = Arc::new(SessionManager::new(
        Arc::clone(&event_store),
        Arc::clone(&capabilities),
        vec![],
    ));
    bind_config_event_bus_for_test(&config, &session_manager);
    astrcode_server::bootstrap::bind_runtime_change_publisher_for_test(
        &extension_runner,
        &capabilities,
        &session_manager,
    );
    let scheduler = TurnScheduler::new(Arc::clone(&session_manager));
    // bundled extensions(含 astrcode-mode、coding 等)经 source
    // generation 加载,与生产 reconcile 同 origin;publication 用测试注入的 LLM
    // 发布同一 extension epoch,既不覆盖测试 provider,也让 turn pin 的 expected
    // epoch 与 runner Stable 一致。
    let bundled_source = astrcode_bundled_extensions::BundledExtensionSource::default();
    let load_context = astrcode_extensions::loader::ExtensionLoadContext {
        working_dir: Some(std::env::temp_dir().to_string_lossy().into_owned()),
        host_router: Some(extension_runner.host_router()),
        transport_profile: Default::default(),
    };
    let publish_capabilities = Arc::clone(&capabilities);
    astrcode_extensions::loader::prepare_extension_generation(
        &extension_runner,
        &load_context,
        &[&bundled_source],
        &BTreeMap::new(),
    )
    .await
    .unwrap_or_else(|errors| panic!("bundled extension load failed: {errors:?}"))
    .commit_with(move |extension_generation| {
        publish_capabilities.publish_runtime_generation_for_extension(
            effective,
            llm_provider,
            extension_generation,
        );
    })
    .await;
    Arc::new(assemble_server_runtime(
        event_store,
        config,
        session_manager,
        scheduler,
        extension_runner,
        capabilities,
        std::env::temp_dir(),
    ))
}

type TestWsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct AcpTestServer {
    server_app: Arc<RuntimeApp>,
    ws_url: String,
    server_handle: tokio::task::JoinHandle<()>,
    _runtime: TestRuntime,
}

impl AcpTestServer {
    async fn start(llm: Arc<dyn LlmProvider>) -> Self {
        let rt = runtime(llm).await;
        let server_app = rt.server_app();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = app_router(Arc::clone(&server_app));
        let shutdown_token = server_app.runtime().shutdown_token().clone();
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    shutdown_token.cancelled().await;
                })
                .await;
        });
        Self {
            server_app,
            ws_url: format!("ws://{addr}/api/acp"),
            server_handle,
            _runtime: rt,
        }
    }

    async fn connect(&self) -> TestWsStream {
        tokio_tungstenite::connect_async(&self.ws_url)
            .await
            .unwrap()
            .0
    }

    async fn connect_initialized(&self) -> (TestWsStream, Value) {
        let mut ws = self.connect().await;
        let (init, _) = call_ws_jsonrpc(
            &mut ws,
            1,
            "initialize",
            agent_client_protocol::v1::schema::InitializeRequest::new(
                agent_client_protocol::schema::ProtocolVersion::V1,
            ),
        )
        .await;
        (ws, init)
    }

    async fn shutdown(self) {
        self.server_app.shutdown().await;
        let _ = self.server_handle.await;
    }
}

async fn send_ws_jsonrpc(ws: &mut TestWsStream, payload: Value) {
    use futures_util::SinkExt as _;
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        payload.to_string().into(),
    ))
    .await
    .unwrap();
}

async fn recv_ws_json(ws: &mut TestWsStream) -> Value {
    use futures_util::StreamExt as _;
    let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for ACP WebSocket message")
        .expect("ACP WebSocket stream ended unexpectedly")
        .expect("ACP WebSocket read error");
    let text = frame.into_text().expect("expected UTF-8 text frame");
    serde_json::from_str(&text).expect("valid JSON-RPC frame")
}

async fn recv_ws_until_id(ws: &mut TestWsStream, id: i64) -> (Value, Vec<Value>) {
    let mut notifications = Vec::new();
    loop {
        let msg = recv_ws_json(ws).await;
        if msg.get("id").and_then(|v| v.as_i64()) == Some(id) {
            return (msg, notifications);
        }
        notifications.push(msg);
    }
}

async fn call_ws_jsonrpc(
    ws: &mut TestWsStream,
    id: i64,
    method: &str,
    params: impl serde::Serialize,
) -> (Value, Vec<Value>) {
    send_ws_jsonrpc(
        ws,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }),
    )
    .await;
    recv_ws_until_id(ws, id).await
}

async fn call_ws_result<T: serde::de::DeserializeOwned>(
    ws: &mut TestWsStream,
    id: i64,
    method: &str,
    params: impl serde::Serialize,
) -> (T, Vec<Value>) {
    let (msg, notifs) = call_ws_jsonrpc(ws, id, method, params).await;
    (
        serde_json::from_value(msg["result"].clone()).unwrap(),
        notifs,
    )
}

#[tokio::test]
async fn acp_websocket_runs_full_turn_and_shares_sessions_with_http_server() {
    use agent_client_protocol::{
        schema::ProtocolVersion,
        v1::schema::{
            ContentBlock, InitializeResponse, NewSessionRequest, NewSessionResponse, PromptRequest,
            PromptResponse, SessionNotification, SessionUpdate, StopReason, TextContent,
        },
    };

    let server = AcpTestServer::start(Arc::new(immediate_llm())).await;

    // 1. Initialize over WebSocket
    let (mut ws, init_msg) = server.connect_initialized().await;
    let init: InitializeResponse = serde_json::from_value(init_msg["result"].clone()).unwrap();
    assert_eq!(init.protocol_version, ProtocolVersion::V1);
    assert_eq!(init.agent_info.as_ref().unwrap().name, "astrcode");

    // 2. Create a session via ACP and confirm the HTTP API sees the exact same session
    let (created, _): (NewSessionResponse, _) = call_ws_result(
        &mut ws,
        2,
        "session/new",
        NewSessionRequest::new(std::env::temp_dir()),
    )
    .await;
    let acp_session_id = created.session_id.to_string();

    let listed: SessionListResponseDto =
        get_json(&app_router(Arc::clone(&server.server_app)), "/api/sessions").await;
    assert!(
        listed
            .sessions
            .iter()
            .any(|s| s.session_id == acp_session_id),
        "ACP session {acp_session_id} should be visible on the shared HTTP server"
    );

    // 3. Submit a prompt and receive streaming session/update notifications + PromptResponse
    let (prompt_response, notifs): (PromptResponse, _) = call_ws_result(
        &mut ws,
        3,
        "session/prompt",
        PromptRequest::new(
            created.session_id.clone(),
            vec![ContentBlock::Text(TextContent::new("hello over ws"))],
        ),
    )
    .await;
    let streamed_text: String = notifs
        .into_iter()
        .filter(|msg| msg.get("method").and_then(|v| v.as_str()) == Some("session/update"))
        .filter_map(|msg| serde_json::from_value::<SessionNotification>(msg["params"].clone()).ok())
        .filter_map(|notif| match notif.update {
            SessionUpdate::AgentMessageChunk(chunk) => match chunk.content {
                ContentBlock::Text(text) => Some(text.text),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(prompt_response.stop_reason, StopReason::EndTurn);
    assert_eq!(streamed_text, "hello from http");

    // 4. Closing one ACP client must NOT shut down the shared server; a second client can connect
    ws.close(None).await.unwrap();
    drop(ws);

    assert!(
        !server.server_app.runtime().shutdown_token().is_cancelled(),
        "disconnecting an ACP WebSocket client must not shut down the server"
    );
    let (_ws2, init2) = server.connect_initialized().await;
    assert!(init2.get("result").is_some());

    server.shutdown().await;
}

#[tokio::test]
async fn acp_websocket_enforces_origin_allowlist() {
    use agent_client_protocol::{schema::ProtocolVersion, v1::schema::InitializeRequest};
    use tokio_tungstenite::tungstenite::{ClientRequestBuilder, Error as WsError, http::Uri};

    let server = AcpTestServer::start(Arc::new(immediate_llm())).await;
    let uri: Uri = server.ws_url.parse().unwrap();

    // Unique RFC 2606 `.invalid` origin cannot collide with any host `ASTRCODE_CORS_ORIGINS`.
    let disallowed_origin = format!("https://disallowed-{}.invalid", uuid::Uuid::new_v4());
    let evil_req = ClientRequestBuilder::new(uri.clone()).with_header("Origin", disallowed_origin);
    let err = tokio_tungstenite::connect_async(evil_req)
        .await
        .expect_err("disallowed Origin must be rejected");
    match err {
        WsError::Http(resp) => assert_eq!(resp.status().as_u16(), 403),
        other => panic!("expected HTTP 403 rejection, got {other:?}"),
    }

    // Allowed desktop origin must upgrade and speak ACP
    let allowed_req = ClientRequestBuilder::new(uri).with_header("Origin", "tauri://localhost");
    let (mut ws, _) = tokio_tungstenite::connect_async(allowed_req).await.unwrap();
    let (init, _) = call_ws_jsonrpc(
        &mut ws,
        1,
        "initialize",
        InitializeRequest::new(ProtocolVersion::V1),
    )
    .await;
    assert!(init.get("result").is_some());

    server.shutdown().await;
}

#[tokio::test]
async fn acp_websocket_rejects_binary_frames_and_closes_on_server_shutdown() {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

    let server = AcpTestServer::start(Arc::new(immediate_llm())).await;

    // Binary frame terminates that connection cleanly without affecting the server
    let mut bad_ws = server.connect().await;
    bad_ws
        .send(Message::Binary(vec![0xff, 0xfe].into()))
        .await
        .unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = bad_ws.next().await {
            if matches!(frame, Ok(Message::Close(_)) | Err(_)) {
                break;
            }
        }
    })
    .await;
    assert!(
        closed.is_ok(),
        "binary frame should terminate ACP WebSocket"
    );

    // Subsequent connection works and receives a clean Close(Going Away) frame on server shutdown
    let (mut ws, _) = server.connect_initialized().await;

    server.server_app.shutdown().await;
    let close_code = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = ws.next().await {
            if let Ok(Message::Close(Some(close))) = frame {
                return Some(close.code);
            }
        }
        None
    })
    .await
    .expect("server shutdown should close active ACP WebSocket connection");
    assert_eq!(
        close_code,
        Some(CloseCode::Away),
        "server shutdown should send a clean WebSocket Close(1001 Away) handshake"
    );
    let _ = server.server_handle.await;
}

#[tokio::test]
async fn acp_websocket_supports_capabilities_list_load_resume_mode_and_delete() {
    use agent_client_protocol::v1::schema::{
        CloseSessionRequest, ContentBlock, DeleteSessionRequest, EmbeddedResource,
        EmbeddedResourceResource, InitializeResponse, ListSessionsRequest, ListSessionsResponse,
        LoadSessionRequest, NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse,
        ResumeSessionRequest, SessionNotification, SessionUpdate, SetSessionConfigOptionRequest,
        SetSessionModeRequest, StopReason, TextContent, TextResourceContents,
    };

    let server = AcpTestServer::start(Arc::new(immediate_llm())).await;

    // 1. Initialize advertises rich stable ACP v1 capabilities
    let (mut ws, init_msg) = server.connect_initialized().await;
    let init: InitializeResponse = serde_json::from_value(init_msg["result"].clone()).unwrap();
    assert!(init.agent_capabilities.load_session);
    assert!(init.agent_capabilities.prompt_capabilities.image);
    assert!(init.agent_capabilities.prompt_capabilities.embedded_context);
    assert!(init.agent_capabilities.session_capabilities.list.is_some());
    assert!(
        init.agent_capabilities
            .session_capabilities
            .delete
            .is_some()
    );
    assert!(
        init.agent_capabilities
            .session_capabilities
            .resume
            .is_some()
    );
    assert!(init.agent_capabilities.session_capabilities.close.is_some());

    // 2. session/new returns modes and emits available_commands_update
    let cwd = std::env::temp_dir();
    let (created, _): (NewSessionResponse, _) = call_ws_result(
        &mut ws,
        2,
        "session/new",
        NewSessionRequest::new(cwd.clone()),
    )
    .await;
    let modes = created
        .modes
        .expect("bundled mode extension should expose modes");
    let text_prompt = |text: &str| {
        PromptRequest::new(
            created.session_id.clone(),
            vec![ContentBlock::Text(TextContent::new(text))],
        )
    };
    assert_eq!(modes.current_mode_id.0.as_ref(), "code");
    assert!(
        modes
            .available_modes
            .iter()
            .any(|m| m.id.0.as_ref() == "plan")
    );

    let cmds_msg = recv_ws_json(&mut ws).await;
    assert_eq!(cmds_msg["method"], "session/update");
    let cmds_notif: SessionNotification =
        serde_json::from_value(cmds_msg["params"].clone()).unwrap();
    let SessionUpdate::AvailableCommandsUpdate(cmds_update) = cmds_notif.update else {
        panic!("expected AvailableCommandsUpdate after session/new");
    };
    assert!(
        cmds_update
            .available_commands
            .iter()
            .any(|c| c.name == "compact")
    );
    assert!(
        cmds_update
            .available_commands
            .iter()
            .any(|c| c.name == "mode")
    );

    // 3. session/prompt accepts embedded text resource + text and emits session_info_update
    let (prompt_resp, prompt_notifs): (PromptResponse, _) = call_ws_result(
        &mut ws,
        3,
        "session/prompt",
        PromptRequest::new(
            created.session_id.clone(),
            vec![
                ContentBlock::Text(TextContent::new("summarize note")),
                ContentBlock::Resource(EmbeddedResource::new(
                    EmbeddedResourceResource::TextResourceContents(
                        TextResourceContents::new("hello resource", "file:///tmp/note.txt")
                            .mime_type(Some("text/plain".into())),
                    ),
                )),
            ],
        ),
    )
    .await;
    assert_eq!(prompt_resp.stop_reason, StopReason::EndTurn);
    assert!(prompt_notifs.iter().any(|n| {
        n.get("method").and_then(|v| v.as_str()) == Some("session/update")
            && n["params"]["update"]["sessionUpdate"] == "session_info_update"
            && n["params"]["update"]["title"] == "summarize note"
    }));

    // Second turn must not overwrite the session's initial title
    let (second_resp, second_notifs): (PromptResponse, _) = call_ws_result(
        &mut ws,
        31,
        "session/prompt",
        text_prompt("follow-up question"),
    )
    .await;
    assert_eq!(second_resp.stop_reason, StopReason::EndTurn);
    assert!(second_notifs.iter().any(|n| {
        n["params"]["update"]["sessionUpdate"] == "session_info_update"
            && n["params"]["update"].get("title").is_none()
            && n["params"]["update"].get("updatedAt").is_some()
    }));

    // 4. session/list returns the session filtered by cwd
    let (listed, _): (ListSessionsResponse, _) = call_ws_result(
        &mut ws,
        4,
        "session/list",
        ListSessionsRequest::new().cwd(cwd.clone()),
    )
    .await;
    assert!(listed.sessions.iter().any(
        |s| s.session_id == created.session_id && s.title.as_deref() == Some("summarize note")
    ));

    // 5. session/set_mode switches mode to plan and emits current_mode_update
    let (mode_msg, _) = call_ws_jsonrpc(
        &mut ws,
        5,
        "session/set_mode",
        SetSessionModeRequest::new(created.session_id.clone(), "plan"),
    )
    .await;
    assert!(mode_msg.get("result").is_some());
    let mode_notif_msg = recv_ws_json(&mut ws).await;
    assert_eq!(
        mode_notif_msg["params"]["update"]["sessionUpdate"],
        "current_mode_update"
    );
    assert_eq!(mode_notif_msg["params"]["update"]["currentModeId"], "plan");

    // Invalid mode returns invalid_params
    let (bad_mode_msg, _) = call_ws_jsonrpc(
        &mut ws,
        6,
        "session/set_mode",
        SetSessionModeRequest::new(created.session_id.clone(), "nonexistent"),
    )
    .await;
    assert_eq!(bad_mode_msg["error"]["code"], -32602);

    // Slash command through session/prompt executes directly without starting an LLM turn:
    // `/mode` updates session mode silently without spamming transcript messages, while
    // display commands such as `/goal` stream an `agent_message_chunk`.
    let (mode_resp, mode_notifs): (PromptResponse, _) =
        call_ws_result(&mut ws, 60, "session/prompt", text_prompt("/mode code")).await;
    assert_eq!(mode_resp.stop_reason, StopReason::EndTurn);
    assert!(
        !mode_notifs
            .iter()
            .any(|n| n["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
    );

    let (cmd_resp, cmd_notifs): (PromptResponse, _) =
        call_ws_result(&mut ws, 61, "session/prompt", text_prompt("/goal")).await;
    assert_eq!(cmd_resp.stop_reason, StopReason::EndTurn);
    assert!(
        cmd_notifs
            .iter()
            .any(|n| n["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
    );

    // Unknown config option returns invalid_params
    let (bad_cfg_msg, _) = call_ws_jsonrpc(
        &mut ws,
        62,
        "session/set_config_option",
        SetSessionConfigOptionRequest::new(created.session_id.clone(), "unknown_option", "value"),
    )
    .await;
    assert_eq!(bad_cfg_msg["error"]["code"], -32602);

    // 6. session/load on a second connection replays history BEFORE LoadSessionResponse
    let (mut ws2, _) = server.connect_initialized().await;

    let (load_msg, replayed_notifs) = call_ws_jsonrpc(
        &mut ws2,
        2,
        "session/load",
        LoadSessionRequest::new(created.session_id.clone(), cwd.clone()),
    )
    .await;
    assert!(load_msg.get("result").is_some());
    assert!(
        replayed_notifs
            .iter()
            .any(|n| n["params"]["update"]["sessionUpdate"] == "user_message_chunk"),
        "session/load should replay user messages before responding"
    );
    assert!(
        replayed_notifs
            .iter()
            .any(|n| n["params"]["update"]["sessionUpdate"] == "agent_message_chunk"),
        "session/load should replay assistant messages before responding"
    );

    // 7. session/resume succeeds without replaying message chunks
    let (resume_msg, resume_pre_notifs) = call_ws_jsonrpc(
        &mut ws2,
        3,
        "session/resume",
        ResumeSessionRequest::new(created.session_id.clone(), cwd),
    )
    .await;
    assert!(resume_msg.get("result").is_some());
    assert!(
        !resume_pre_notifs
            .iter()
            .any(|n| n["params"]["update"]["sessionUpdate"] == "user_message_chunk"),
        "session/resume must not replay message history"
    );

    // 8. session/close and session/delete remove the session
    let (close_msg, _) = call_ws_jsonrpc(
        &mut ws2,
        4,
        "session/close",
        CloseSessionRequest::new(created.session_id.clone()),
    )
    .await;
    assert!(close_msg.get("result").is_some());

    let (del_msg, _) = call_ws_jsonrpc(
        &mut ws2,
        5,
        "session/delete",
        DeleteSessionRequest::new(created.session_id.clone()),
    )
    .await;
    assert!(del_msg.get("result").is_some());

    let (list_after, _): (ListSessionsResponse, _) =
        call_ws_result(&mut ws2, 6, "session/list", ListSessionsRequest::new()).await;
    assert!(
        !list_after
            .sessions
            .iter()
            .any(|s| s.session_id == created.session_id)
    );

    server.shutdown().await;
}

#[tokio::test]
async fn acp_websocket_cancels_in_flight_prompt_without_blocking_dispatch_loop() {
    use agent_client_protocol::v1::schema::{
        CancelNotification, ContentBlock, NewSessionRequest, NewSessionResponse, PromptRequest,
        PromptResponse, StopReason, TextContent,
    };

    let server = AcpTestServer::start(Arc::new(PendingLlm)).await;
    let (mut ws, _) = server.connect_initialized().await;

    let (created, _): (NewSessionResponse, _) = call_ws_result(
        &mut ws,
        2,
        "session/new",
        NewSessionRequest::new(std::env::temp_dir()),
    )
    .await;

    // Start an in-flight prompt backed by PendingLlm, then cancel on the SAME connection
    send_ws_jsonrpc(
        &mut ws,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": PromptRequest::new(
                created.session_id.clone(),
                vec![ContentBlock::Text(TextContent::new("hang until cancelled"))],
            ),
        }),
    )
    .await;

    tokio::time::sleep(Duration::from_millis(100)).await;
    send_ws_jsonrpc(
        &mut ws,
        json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": CancelNotification::new(created.session_id.clone()),
        }),
    )
    .await;

    let (prompt_msg, _) = recv_ws_until_id(&mut ws, 3).await;
    let prompt_resp: PromptResponse = serde_json::from_value(prompt_msg["result"].clone()).unwrap();
    assert_eq!(prompt_resp.stop_reason, StopReason::Cancelled);

    server.shutdown().await;
}

#[tokio::test]
async fn workspace_routes_enforce_sandbox_optimistic_lock_and_diff() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn answer() -> u32 {\n    41\n}\n",
    )
    .unwrap();
    fs::write(root.join(".env"), "SECRET=do-not-expose\n").unwrap();

    // Initialize a local git repo so `/changes` and `/diff` exercise the Git path over HTTP.
    let git_ok = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(root)
        .status()
        .is_ok_and(|s| s.success());
    if git_ok {
        for args in [
            ["config", "user.email", "test@astrcode.local"].as_slice(),
            &["config", "user.name", "AstrCode Test"],
            &["add", "src/lib.rs"],
            &["commit", "-q", "-m", "init"],
        ] {
            let _ = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .status();
        }
    }

    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    let encoded_root = encode_query_component(&root.to_string_lossy());
    let draft_search: WorkspaceSearchResponseDto = get_json(
        &app,
        &format!("/api/workspace/search?workingDir={encoded_root}&q=lib"),
    )
    .await;
    assert!(
        draft_search
            .items
            .iter()
            .any(|item| item.path == "src/lib.rs")
    );
    assert!(!draft_search.items.iter().any(|item| item.path == ".env"));
    assert_eq!(
        get_resp(&app, "/api/workspace/search?workingDir=relative/path&q=lib")
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let encoded_env_dir = encode_query_component(&root.join(".ssh").to_string_lossy());
    assert_eq!(
        get_resp(
            &app,
            &format!("/api/workspace/search?workingDir={encoded_env_dir}&q=id"),
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );

    let session_id = create_session_in(&app, &root.to_string_lossy()).await;
    let ws_base = format!("/api/sessions/{session_id}/workspace");

    // 1. Tree listing excludes sensitive files such as `.env`.
    let tree: WorkspaceTreeResponseDto = get_json(&app, &format!("{ws_base}/tree?depth=2")).await;
    assert!(tree.entries.iter().any(|entry| entry.path == "src"));
    assert!(!tree.entries.iter().any(|entry| entry.name == ".env"));

    // 2. Direct read of `.env`, path traversal, and empty path are rejected.
    assert_eq!(
        get_resp(&app, &format!("{ws_base}/file?path=.env"))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_resp(&app, &format!("{ws_base}/file?path=../secret.txt"))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_resp(&app, &format!("{ws_base}/file?path="))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );

    // 3. Search finds `src/lib.rs` and never leaks `.env`.
    let search: WorkspaceSearchResponseDto =
        get_json(&app, &format!("{ws_base}/search?q=lib")).await;
    assert!(search.items.iter().any(|item| item.path == "src/lib.rs"));
    assert!(!search.items.iter().any(|item| item.path == ".env"));

    // 4. Read `src/lib.rs`, verify stale-etag conflict returns 409 with currentEtag, then save with
    //    valid etag.
    let initial_file: WorkspaceFileResponseDto =
        get_json(&app, &format!("{ws_base}/file?path=src/lib.rs")).await;
    assert_eq!(initial_file.total_lines, 3);

    let file_uri = format!("{ws_base}/file");
    let conflict_res = put_json_value(
        &app,
        &file_uri,
        json!({
            "path": "src/lib.rs",
            "content": "pub fn answer() -> u32 {\n    42\n}\n",
            "expectedEtag": "stale-etag"
        }),
    )
    .await;
    assert_eq!(conflict_res.status(), StatusCode::CONFLICT);
    let conflict_json: Value = json_body(conflict_res).await;
    assert_eq!(conflict_json["code"], "workspace_etag_conflict");
    assert_eq!(conflict_json["currentEtag"], initial_file.etag);

    let saved: WriteWorkspaceFileResponseDto = assert_ok_json(
        put_json_value(
            &app,
            &file_uri,
            json!({
                "path": "src/lib.rs",
                "content": "pub fn answer() -> u32 {\n    42\n}\n",
                "expectedEtag": initial_file.etag
            }),
        )
        .await,
    )
    .await;
    assert_ne!(saved.etag, initial_file.etag);

    // 5. Verify `/changes` and `/diff` reflect the edit when git is available.
    if git_ok {
        let changes: WorkspaceChangesResponseDto =
            get_json(&app, &format!("{ws_base}/changes")).await;
        assert!(changes.files.iter().any(|f| f.path == "src/lib.rs"));

        let diff: WorkspaceFileDiffResponseDto =
            get_json(&app, &format!("{ws_base}/diff?path=src/lib.rs")).await;
        assert_eq!(diff.path, "src/lib.rs");
        assert!(diff.original_content.contains("41"));
        assert!(diff.modified_content.contains("42"));
    }
}

#[tokio::test]
async fn authenticated_extension_http_binds_optional_session_scope() {
    struct SessionProbeExtension;
    struct SessionProbeHandler;

    #[async_trait::async_trait]
    impl ExtensionHttpHandler for SessionProbeHandler {
        async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
            Ok(ExtensionHttpResponse::json(
                200,
                json!({
                    "hasSessionScope": ctx.host().session_state().is_ok(),
                    "hasSessionDataDir": ctx.paths().session_data_dir().is_ok(),
                }),
            ))
        }
    }

    #[async_trait::async_trait]
    impl Extension for SessionProbeExtension {
        fn manifest(&self) -> ExtensionManifest {
            manifest("session-probe-http")
                .version("test")
                .description("Session-scoped HTTP probe extension")
                .capability(ExtensionCapability::AuthenticatedHttp)
                .build()
        }

        fn register(&self, registrar: &mut Registrar) {
            registrar.http_route(
                ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/probe"),
                Arc::new(SessionProbeHandler),
            );
        }
    }

    let rt = runtime_with_extensions(
        Arc::new(immediate_llm()),
        vec![Arc::new(SessionProbeExtension)],
    )
    .await;
    let app = rt.router();
    let temp = tempfile::tempdir().unwrap();
    let session_id = create_session_in(&app, &temp.path().to_string_lossy()).await;

    // 1. Valid sessionId query binds session context onto HttpContext.
    let bound_body: Value = get_json(
        &app,
        &format!("/api/extensions/session-probe-http/probe?sessionId={session_id}"),
    )
    .await;
    assert_eq!(bound_body["hasSessionScope"], true);

    // 2. Unknown sessionId is rejected with 404 before invoking the extension handler.
    let missing = get_resp(
        &app,
        "/api/extensions/session-probe-http/probe?sessionId=does-not-exist",
    )
    .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // 3. Omitting sessionId continues to invoke the handler unscoped.
    let unscoped_body: Value = get_json(&app, "/api/extensions/session-probe-http/probe").await;
    assert_eq!(unscoped_body["hasSessionScope"], false);
}

#[tokio::test]
async fn mutating_http_routes_block_cross_origin_requests_and_allow_loopback_or_tauri() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    let post_with_origin =
        |uri: &'static str, origin: &'static str, json_body_str: Option<&'static str>| {
            let mut builder = Request::builder()
                .method(Method::POST)
                .uri(uri)
                .header(header::ORIGIN, origin);
            let body = if let Some(raw) = json_body_str {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(raw)
            } else {
                Body::empty()
            };
            let app = app.clone();
            async move { app.oneshot(builder.body(body).unwrap()).await.unwrap() }
        };

    let blocked = post_with_origin("/api/config/reload", "https://evil.example", None).await;
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        json_body::<ConversationErrorEnvelopeDto>(blocked)
            .await
            .code,
        "origin_not_allowed"
    );

    let null_origin = post_with_origin("/api/config/reload", "null", None).await;
    assert_eq!(null_origin.status(), StatusCode::FORBIDDEN);

    for allowed_origin in [
        "http://127.0.0.1:3847",
        "http://localhost:5173",
        "http://[::1]:3847",
        "tauri://localhost",
    ] {
        let allowed = post_with_origin(
            "/api/sessions",
            allowed_origin,
            Some(r#"{"workingDir":"."}"#),
        )
        .await;
        assert_eq!(
            allowed.status(),
            StatusCode::OK,
            "expected allowed origin `{allowed_origin}`"
        );
    }
}

#[tokio::test]
async fn model_test_route_reports_stream_failure_and_validates_request_contract() {
    let failing_llm = Arc::new(ScriptedLlm::always(vec![LlmEvent::Failed {
        error: Box::new(astrcode_core::llm::LlmError::InvalidApiKey {
            status: 401,
            message: "invalid credentials".into(),
        }),
    }]));
    let rt = runtime(failing_llm).await;
    let app = rt.router();

    let missing_ct = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/models/test")
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_ct.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    assert_eq!(
        post_json(&app, "/api/models/test", "{").await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post_json(
            &app,
            "/api/models/test",
            r#"{"profileName":"only-profile"}"#
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    let body: ModelTestResponseDto =
        assert_ok_json(post_json(&app, "/api/models/test", "{}").await).await;
    assert!(!body.success, "LlmEvent::Failed must not report success");
    assert!(
        body.message.contains("invalid credentials"),
        "unexpected error message: {}",
        body.message
    );
}

#[tokio::test]
async fn workbench_and_ui_kit_do_not_reflect_forwarded_host_or_set_wildcard_cors() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();

    let html_resp = get_with_headers(
        &app,
        "/api/extensions/astrcode-coding/ui/index.html",
        &[("x-forwarded-host", "attacker.example")],
    )
    .await;
    assert_eq!(html_resp.status(), StatusCode::OK);
    let csp = html_resp
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        !csp.contains("attacker.example"),
        "CSP reflected header: {csp}"
    );
    assert!(
        csp.contains("frame-ancestors "),
        "CSP missing frame-ancestors: {csp}"
    );
    assert_ne!(
        html_resp
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );

    let ui_kit_resp = get_resp(&app, "/api/ui-kit/astrcode-bridge.js").await;
    assert_eq!(ui_kit_resp.status(), StatusCode::OK);
    assert_ne!(
        ui_kit_resp
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );
}

#[tokio::test]
async fn conversation_items_rejects_cursor_above_i64_max() {
    let rt = runtime(Arc::new(immediate_llm())).await;
    let app = rt.router();
    let session_id = create_session(&app).await;

    let resp = get_resp(
        &app,
        &format!(
            "/api/sessions/{session_id}/conversation/items?before=timeline-v1:e:8000000000000000"
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}
