use std::{collections::BTreeMap, fs, path::PathBuf, sync::Arc, time::Duration};

use astrcode_core::{
    config::{
        ContextSettings, EffectiveConfig, ExtensionSettings, LlmSettings, ProviderAuthScheme,
        ProviderWireFormat,
    },
    event::{
        CustomEventData, DurableEvent, DurableEventPayload, LiveEvent, LiveEventPayload,
        StoredEvent,
    },
    llm::{
        LlmContent, LlmEvent, LlmProvider,
        testing::{PendingLlm, ScriptedLlm},
    },
    message_attachment::MAX_ATTACHMENT_CONTENT_BYTES,
    tool::{SessionToolSelection, ToolResult, ToolResultArtifactSlice},
    types::{Cursor, SessionId, new_message_id, new_turn_id},
};
use astrcode_extension_sdk::{
    builder::manifest,
    extension::{
        CustomEventContext, CustomEventDisposition, CustomEventHandler, CustomEventSubscription,
        ExtensionCall, ExtensionCapability, ExtensionError, ExtensionHttpHandler,
        ExtensionHttpMethod, ExtensionHttpResponse, ExtensionHttpRoute, ExtensionManifest,
        HttpContext, MAX_EXTENSION_HTTP_BODY_BYTES, Registrar,
    },
};
use astrcode_extensions::{Extension, testing::extension_runner_with_extensions};
use astrcode_protocol::{
    http::{
        CommandCompletionResponse, CommandInvokeResponse, CompactSessionResponse,
        ConfigureSessionToolsResponse, ConversationBlockDto, ConversationErrorEnvelopeDto,
        ConversationItemsPageResponseDto, ConversationStateResponseDto, CreateDirectoryResponseDto,
        CreateSessionResponseDto, CustomEventConsumerListResponseDto, CustomEventConsumerStatusDto,
        ListDirectoriesResponseDto, PromptSubmitResponse, ProviderCatalogResponseDto,
        RemoveProfileResponseDto, SessionListResponseDto, SessionModelResponseDto,
        SlashCommandListResponseDto, ToolSelectionDto, UpsertProfileResponseDto,
        WorkspaceChangesResponseDto, WorkspaceFileDiffResponseDto, WorkspaceFileResponseDto,
        WorkspaceSearchResponseDto, WorkspaceTreeResponseDto, WriteWorkspaceFileResponseDto,
    },
    wire::{ProviderAuthSchemeDto, ProviderWireFormatDto},
};
use astrcode_server::{
    bootstrap::{ServerApp, ServerRuntime},
    http::router as app_router,
    test_support::{
        ConfigManager, MAX_PROMPT_TEXT_BYTES, SessionManager, TurnScheduler,
        assemble_server_runtime, bind_config_event_bus_for_test, router_with_event_bus,
        session_started_event_for_test, shutdown_extensions_for_test,
    },
};
use astrcode_session_projection::{SessionReadModel, SessionSummary};
use astrcode_storage::{
    EventReader, SessionEventJournal, SessionPathResolver, SessionReader, SessionStore,
    StorageError, ToolResultArtifactInput, ToolResultArtifactRef, ToolResultArtifactStore,
    in_memory::InMemoryEventStore,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use base64::Engine as _;
use http_body_util::BodyExt;
use tower::ServiceExt;

fn router(runtime: Arc<ServerRuntime>) -> Router {
    app_router(ServerApp::new(runtime))
}

struct HttpRoutesExtension;

struct HttpRoutesHandler;

struct EventConsumerHttpExtension;

struct EventConsumerHttpHandler;

#[async_trait::async_trait]
impl ExtensionHttpHandler for HttpRoutesHandler {
    async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        let request = ctx.request();
        Ok(ExtensionHttpResponse::json(
            201,
            serde_json::json!({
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

#[async_trait::async_trait]
impl Extension for EventConsumerHttpExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest("event-consumer-http-test")
            .version("test")
            .description("Event consumer HTTP control test extension")
            .capability(ExtensionCapability::ConsumeCustomEvents)
            .build()
    }

    fn register(&self, registrar: &mut Registrar) {
        registrar.on_custom_event(
            CustomEventSubscription::from_extension("producer", "job.completed"),
            0,
            Arc::new(EventConsumerHttpHandler),
        );
    }
}

#[async_trait::async_trait]
impl CustomEventHandler for EventConsumerHttpHandler {
    async fn handle(
        &self,
        _ctx: CustomEventContext,
    ) -> Result<CustomEventDisposition, ExtensionError> {
        Ok(CustomEventDisposition::Ack)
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
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(runtime);

    for origin in [
        "tauri://localhost",
        "http://tauri.localhost",
        "https://tauri.localhost",
    ] {
        let response = app
            .clone()
            .oneshot(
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
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&origin.parse().unwrap())
        );
    }

    let untrusted = app
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/api/sessions/session-1/stream")
                .header(header::ORIGIN, "https://example.com")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .header(
                    header::ACCESS_CONTROL_REQUEST_HEADERS,
                    "authorization,cache-control",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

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
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let created = post_json_owned(
        app.clone(),
        "/api/sessions",
        r#"{"workingDir":".","toolSelection":{"mode":"all","except":[" shell ","shell"]}}"#.into(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::OK);
    let session_id = serde_json::from_slice::<CreateSessionResponseDto>(&body_bytes(created).await)
        .unwrap()
        .session_id;
    let initial_model = runtime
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

    let configured = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(&uri)
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"selection":{"mode":"only","names":["write"," read ","write"]}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let configured_status = configured.status();
    let configured_body = body_bytes(configured).await;
    assert_eq!(
        configured_status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&configured_body)
    );
    let configured =
        serde_json::from_slice::<ConfigureSessionToolsResponse>(&configured_body).unwrap();
    assert_eq!(
        configured.selection,
        ToolSelectionDto::Only {
            names: vec!["read".into(), "write".into()]
        }
    );

    let read_model = runtime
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

    let invalid = app
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"selection":{"mode":"all","except":[" "]}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn extension_http_routes_allow_only_declared_public_routes() {
    let runtime = runtime_with_extensions(
        Arc::new(immediate_llm()),
        vec![Arc::new(HttpRoutesExtension)],
    )
    .await;
    let app = router(Arc::clone(&runtime));

    let public = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/plugin-probe/7?mode=public")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"source":"public"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(public.status(), StatusCode::CREATED);

    let protected_path = "/api/extensions/http-routes-test/protected-probe/8";
    let authenticated = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(protected_path)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"source":"authenticated"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(authenticated.status(), StatusCode::CREATED);

    let non_json_protected = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(protected_path)
                .header("content-type", "text/plain")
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

    let unknown = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/not-a-plugin-route")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn provider_catalog_route_returns_endpoint_presets() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));

    let catalog = get_json::<ProviderCatalogResponseDto>(app, "/api/config/provider-catalog").await;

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
        let mut caps = serde_json::json!({
            "promptCacheKey": false,
            "streamUsage": false,
            "strictToolUse": true
        });
        if let Some(value) = retention {
            caps["promptCacheRetention"] = serde_json::json!(value);
        }
        let body = serde_json::json!({
            "originalName": retention.map(|_| "claude-official"),
            "name": "claude-official",
            "providerKind": "anthropic",
            "wireFormat": "anthropic_messages",
            "authScheme": "x_api_key",
            "baseUrl": "https://api.anthropic.com/v1",
            "apiKey": "env:ANTHROPIC_API_KEY",
            "capabilities": caps,
            "models": [{ "id": "claude-sonnet-4-6" }]
        })
        .to_string();
        assert_eq!(
            post_json_owned(
                router(Arc::clone(&runtime)),
                "/api/config/profiles/upsert",
                body,
            )
            .await
            .status(),
            StatusCode::OK
        );
        let cfg = get_json::<serde_json::Value>(router(Arc::clone(&runtime)), "/api/config").await;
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
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let first = post_json_owned(
        app.clone(),
        "/api/config/profiles/upsert",
        serde_json::json!({
            "name": "concurrent-qwen",
            "providerKind": "qwen",
            "wireFormat": "openai_chat_completions",
            "authScheme": "bearer",
            "baseUrl": "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "apiKey": "env:DASHSCOPE_API_KEY",
            "models": [{ "id": "qwen3-coder-plus" }]
        })
        .to_string(),
    );
    let second = post_json_owned(
        app,
        "/api/config/profiles/upsert",
        serde_json::json!({
            "name": "concurrent-compatible",
            "providerKind": "openai-compatible",
            "wireFormat": "openai_chat_completions",
            "authScheme": "bearer",
            "baseUrl": "https://concurrent.example.test/v1",
            "models": [{ "id": "test-model" }]
        })
        .to_string(),
    );

    let (first, second) = tokio::join!(first, second);
    let first = response_status_and_body(first).await;
    let second = response_status_and_body(second).await;
    assert_eq!(first.0, StatusCode::OK, "first response: {}", first.1);
    assert_eq!(second.0, StatusCode::OK, "second response: {}", second.1);

    let config = runtime.config_manager().raw_config_snapshot();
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
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let body = serde_json::json!({
        "name": "openai-compatible",
        "providerKind": "openai-compatible",
        "wireFormat": "openai_chat_completions",
        "authScheme": "bearer",
        "baseUrl": "https://api.example.test/v1",
        "apiKey": "test-key-from-settings",
        "models": [{ "id": "custom-model" }],
        "activateModelId": "custom-model"
    })
    .to_string();

    let response = post_json_owned(app.clone(), "/api/config/profiles/upsert", body).await;

    assert_eq!(response.status(), StatusCode::OK);
    let applied: UpsertProfileResponseDto =
        serde_json::from_slice(&body_bytes(response).await).unwrap();
    assert_eq!(applied.profile_name, "openai-compatible");
    assert!(applied.activated);

    let config = runtime.config_manager().raw_config_snapshot();
    assert_eq!(config.active_profile, "openai-compatible");
    assert_eq!(config.active_model, "custom-model");
    let profile = config
        .profiles
        .iter()
        .find(|profile| profile.name == "openai-compatible")
        .expect("custom provider profile was persisted");
    assert_eq!(profile.base_url, "https://api.example.test/v1");
    assert_eq!(profile.api_key.as_deref(), Some("test-key-from-settings"));

    let body = serde_json::json!({
        "originalName": "openai-compatible",
        "name": "openai-compatible",
        "providerKind": "openai-compatible",
        "wireFormat": "openai_chat_completions",
        "authScheme": "bearer",
        "baseUrl": "https://api.changed.example.test/v1",
        "models": [{ "id": "custom-model" }],
        "activateModelId": "custom-model"
    })
    .to_string();
    let response = post_json_owned(app.clone(), "/api/config/profiles/upsert", body).await;

    assert_eq!(response.status(), StatusCode::OK);
    let config = runtime.config_manager().raw_config_snapshot();
    let profile = config
        .profiles
        .iter()
        .find(|profile| profile.name == "openai-compatible")
        .expect("custom provider profile was persisted");
    assert_eq!(profile.base_url, "https://api.changed.example.test/v1");
    assert_eq!(profile.api_key.as_deref(), Some("test-key-from-settings"));

    let body = serde_json::json!({
        "profileName": "openai-compatible"
    })
    .to_string();
    let response = post_json_owned(app, "/api/config/profiles/remove", body).await;

    assert_eq!(response.status(), StatusCode::OK);
    let removed: RemoveProfileResponseDto =
        serde_json::from_slice(&body_bytes(response).await).unwrap();
    assert_eq!(removed.removed_profile_name, "openai-compatible");
    assert!(removed.active_profile.is_empty());
    let config = runtime.config_manager().raw_config_snapshot();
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
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));

    let unknown_profile = post_json_owned(
        app.clone(),
        "/api/config/model-options",
        serde_json::json!({
            "profileName": "nonexistent",
            "modelId": "test",
            "thinking": { "enabled": true, "effort": "high" }
        })
        .to_string(),
    )
    .await;
    assert_eq!(unknown_profile.status(), StatusCode::BAD_REQUEST);
    let err: serde_json::Value =
        serde_json::from_slice(&body_bytes(unknown_profile).await).unwrap();
    assert_eq!(err["code"], "unknown_profile");

    let nocap_resp = post_json_owned(
        app.clone(),
        "/api/config/profiles/upsert",
        serde_json::json!({
            "name": "nocap-profile",
            "providerKind": "openai-compatible",
            "wireFormat": "openai_chat_completions",
            "authScheme": "bearer",
            "baseUrl": "https://api.example.com/v1",
            "models": [{ "id": "gpt-4.1" }]
        })
        .to_string(),
    )
    .await;
    assert_eq!(nocap_resp.status(), StatusCode::OK);

    let unknown_model = post_json_owned(
        app.clone(),
        "/api/config/model-options",
        serde_json::json!({
            "profileName": "nocap-profile",
            "modelId": "no-such-model",
            "thinking": { "enabled": true }
        })
        .to_string(),
    )
    .await;
    assert_eq!(unknown_model.status(), StatusCode::BAD_REQUEST);
    let err: serde_json::Value = serde_json::from_slice(&body_bytes(unknown_model).await).unwrap();
    assert_eq!(err["code"], "unknown_model");

    let nocap_thinking = post_json_owned(
        app.clone(),
        "/api/config/model-options",
        serde_json::json!({
            "profileName": "nocap-profile",
            "modelId": "gpt-4.1",
            "thinking": { "enabled": true, "effort": "high" }
        })
        .to_string(),
    )
    .await;
    assert_eq!(nocap_thinking.status(), StatusCode::BAD_REQUEST);
    let err: serde_json::Value = serde_json::from_slice(&body_bytes(nocap_thinking).await).unwrap();
    assert_eq!(err["code"], "no_thinking_capability");

    let deepseek_default_model = "deepseek-v4-flash";
    let ds_resp = post_json_owned(
        app.clone(),
        "/api/config/profiles/upsert",
        serde_json::json!({
            "name": "thinking-test",
            "providerKind": "deepseek",
            "wireFormat": "openai_chat_completions",
            "authScheme": "bearer",
            "baseUrl": "https://api.deepseek.com",
            "models": [{ "id": deepseek_default_model }]
        })
        .to_string(),
    )
    .await;
    assert_eq!(ds_resp.status(), StatusCode::OK);

    let enable_resp = post_json_owned(
        app.clone(),
        "/api/config/model-options",
        serde_json::json!({
            "profileName": "thinking-test",
            "modelId": deepseek_default_model,
            "thinking": { "enabled": true }
        })
        .to_string(),
    )
    .await;
    assert_eq!(enable_resp.status(), StatusCode::OK);

    let config_resp = get_json::<serde_json::Value>(app.clone(), "/api/config").await;
    let profiles = config_resp["profiles"].as_array().unwrap();
    let test_profile = profiles
        .iter()
        .find(|p| p["name"] == "thinking-test")
        .unwrap();
    let model = &test_profile["models"][0];
    assert_eq!(model["id"], deepseek_default_model);
    assert_eq!(model["modelOptions"]["thinking"]["enabled"], true);
    assert!(model.get("thinking").is_none());
    let cap = &model["thinkingCapability"];
    assert_eq!(cap["allowedEffort"], serde_json::json!([]));
    assert_eq!(cap["canDisable"], true);
    assert!(
        cap.get("wireMapping").is_none(),
        "provider wire encoding must stay out of the UI contract"
    );

    let disable_resp = post_json_owned(
        app.clone(),
        "/api/config/model-options",
        serde_json::json!({
            "profileName": "thinking-test",
            "modelId": deepseek_default_model,
            "thinking": { "enabled": false }
        })
        .to_string(),
    )
    .await;
    assert_eq!(disable_resp.status(), StatusCode::OK);
    let config = runtime.config_manager().raw_config_snapshot();
    let model = config
        .profiles
        .iter()
        .find(|p| p.name == "thinking-test")
        .unwrap()
        .models
        .iter()
        .find(|m| m.id == deepseek_default_model)
        .unwrap();
    assert_eq!(
        model
            .model_options
            .as_ref()
            .and_then(|opts| opts.thinking.as_ref())
            .map(|thinking| thinking.enabled),
        Some(false)
    );

    let null_resp = post_json_owned(
        app.clone(),
        "/api/config/model-options",
        serde_json::json!({
            "profileName": "thinking-test",
            "modelId": deepseek_default_model,
            "thinking": null
        })
        .to_string(),
    )
    .await;
    assert_eq!(null_resp.status(), StatusCode::OK);
    let config = runtime.config_manager().raw_config_snapshot();
    let model = config
        .profiles
        .iter()
        .find(|p| p.name == "thinking-test")
        .unwrap()
        .models
        .iter()
        .find(|m| m.id == deepseek_default_model)
        .unwrap();
    assert!(model.model_options.is_none());

    let o3_resp = post_json_owned(
        app.clone(),
        "/api/config/profiles/upsert",
        serde_json::json!({
            "name": "cannot-disable-test",
            "providerKind": "openai",
            "wireFormat": "openai_responses",
            "authScheme": "bearer",
            "baseUrl": "https://api.openai.com/v1",
            "models": [{ "id": "o3-mini" }]
        })
        .to_string(),
    )
    .await;
    assert_eq!(o3_resp.status(), StatusCode::OK);

    let cannot_disable = post_json_owned(
        app,
        "/api/config/model-options",
        serde_json::json!({
            "profileName": "cannot-disable-test",
            "modelId": "o3-mini",
            "thinking": { "enabled": false }
        })
        .to_string(),
    )
    .await;
    assert_eq!(cannot_disable.status(), StatusCode::BAD_REQUEST);
    let error: serde_json::Value =
        serde_json::from_slice(&body_bytes(cannot_disable).await).unwrap();
    assert_eq!(error["code"], "invalid_thinking_config");
}

#[tokio::test]
async fn profile_upsert_supports_multiple_models_preserves_options_and_renames() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));

    // 1. 新增包含多个模型和显式限制参数的 profile，并激活其中一个模型
    let create_body = serde_json::json!({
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
    })
    .to_string();
    let create_resp =
        post_json_owned(app.clone(), "/api/config/profiles/upsert", create_body).await;
    assert_eq!(create_resp.status(), StatusCode::OK);
    let created: astrcode_protocol::http::UpsertProfileResponseDto =
        serde_json::from_slice(&body_bytes(create_resp).await).unwrap();
    assert!(created.activated);

    // 2. 开启 thinking 后，再单独更新 maxTokens/contextLimit，应保留已有 thinking 配置
    let set_thinking = serde_json::json!({
        "profileName": "ds-work",
        "modelId": "deepseek-v4-flash",
        "thinking": { "enabled": true }
    })
    .to_string();
    assert_eq!(
        post_json_owned(app.clone(), "/api/config/model-options", set_thinking)
            .await
            .status(),
        StatusCode::OK
    );

    let set_limits = serde_json::json!({
        "profileName": "ds-work",
        "modelId": "deepseek-v4-flash",
        "maxTokens": 12288,
        "contextLimit": 131072
    })
    .to_string();
    assert_eq!(
        post_json_owned(app.clone(), "/api/config/model-options", set_limits)
            .await
            .status(),
        StatusCode::OK
    );

    // 3. 明文 key 在 GET /api/config 中绝不返回 apiKeyHint；替换为 env: 引用后返回 hint
    let cfg_before = get_json::<serde_json::Value>(app.clone(), "/api/config").await;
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
    let rename_body = serde_json::json!({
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
    })
    .to_string();
    let rename_resp =
        post_json_owned(app.clone(), "/api/config/profiles/upsert", rename_body).await;
    assert_eq!(rename_resp.status(), StatusCode::OK);

    // 额外创建一个使用 env: 引用（非激活）的 profile 验证 apiKeyHint 展示
    let env_profile_body = serde_json::json!({
        "name": "ds-env-hint",
        "providerKind": "deepseek",
        "wireFormat": "openai_chat_completions",
        "authScheme": "bearer",
        "baseUrl": "https://api.deepseek.com",
        "apiKey": "env:DEEPSEEK_CUSTOM_KEY",
        "models": [{ "id": "deepseek-v4-flash" }]
    })
    .to_string();
    assert_eq!(
        post_json_owned(app.clone(), "/api/config/profiles/upsert", env_profile_body)
            .await
            .status(),
        StatusCode::OK
    );

    let cfg_renamed = get_json::<serde_json::Value>(app.clone(), "/api/config").await;
    assert_eq!(cfg_renamed["activeProfile"], "ds-renamed");
    assert!(cfg_renamed.get("activeSmallProfile").is_none());
    assert!(cfg_renamed.get("activeSmallModel").is_none());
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
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));

    let upsert_body = serde_json::json!({
        "name": "ds-session",
        "providerKind": "deepseek",
        "wireFormat": "openai_chat_completions",
        "authScheme": "bearer",
        "baseUrl": "https://api.deepseek.com",
        "apiKey": "sk-session-test",
        "models": [
            { "id": "deepseek-chat" },
            { "id": "deepseek-reasoner" }
        ],
        "activateModelId": "deepseek-chat"
    })
    .to_string();
    assert_eq!(
        post_json_owned(app.clone(), "/api/config/profiles/upsert", upsert_body)
            .await
            .status(),
        StatusCode::OK
    );

    let create_resp = post_json_owned(
        app.clone(),
        "/api/sessions",
        serde_json::json!({ "workingDir": "." }).to_string(),
    )
    .await;
    assert_eq!(create_resp.status(), StatusCode::OK);
    let created: CreateSessionResponseDto =
        serde_json::from_slice(&body_bytes(create_resp).await).unwrap();

    // 默认跟随全局默认
    let initial: SessionModelResponseDto = get_json(
        app.clone(),
        &format!("/api/sessions/{}/model", created.session_id),
    )
    .await;
    assert_eq!(initial.profile_name, "ds-session");
    assert_eq!(initial.model_id, "deepseek-chat");
    assert!(!initial.is_override);

    // 显式覆盖当前会话模型
    let set_override = put_json_owned(
        app.clone(),
        &format!("/api/sessions/{}/model", created.session_id),
        serde_json::json!({
            "profileName": "ds-session",
            "modelId": "deepseek-reasoner"
        })
        .to_string(),
    )
    .await;
    assert_eq!(set_override.status(), StatusCode::OK);
    let updated: SessionModelResponseDto =
        serde_json::from_slice(&body_bytes(set_override).await).unwrap();
    assert_eq!(updated.profile_name, "ds-session");
    assert_eq!(updated.model_id, "deepseek-reasoner");
    assert!(updated.is_override);

    let fetched: SessionModelResponseDto = get_json(
        app.clone(),
        &format!("/api/sessions/{}/model", created.session_id),
    )
    .await;
    assert!(fetched.is_override);
    assert_eq!(fetched.model_id, "deepseek-reasoner");

    // 恢复跟随全局默认
    let reset = put_json_owned(
        app.clone(),
        &format!("/api/sessions/{}/model", created.session_id),
        serde_json::json!({ "inheritDefault": true }).to_string(),
    )
    .await;
    assert_eq!(reset.status(), StatusCode::OK);
    let reset_dto: SessionModelResponseDto =
        serde_json::from_slice(&body_bytes(reset).await).unwrap();
    assert_eq!(reset_dto.model_id, "deepseek-chat");
    assert!(!reset_dto.is_override);

    // 非法模型返回 400
    let invalid = put_json_owned(
        app.clone(),
        &format!("/api/sessions/{}/model", created.session_id),
        serde_json::json!({
            "profileName": "ds-session",
            "modelId": "missing-model"
        })
        .to_string(),
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

    // 不存在的会话返回 404
    let missing = put_json_owned(
        app,
        "/api/sessions/nonexistent-session/model",
        serde_json::json!({ "inheritDefault": true }).to_string(),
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
                axum::Json(serde_json::json!({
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
                    axum::http::StatusCode::OK,
                    [(
                        axum::http::header::CONTENT_TYPE,
                        "text/event-stream; charset=utf-8",
                    )],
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

    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));

    let upsert_body = serde_json::json!({
        "name": "mock-openai",
        "providerKind": "openai-compatible",
        "wireFormat": "openai_chat_completions",
        "authScheme": "none",
        "baseUrl": format!("http://{addr}/v1"),
        "models": [{ "id": "gpt-4.1" }]
    })
    .to_string();
    assert_eq!(
        post_json_owned(app.clone(), "/api/config/profiles/upsert", upsert_body)
            .await
            .status(),
        StatusCode::OK
    );

    let fetch_resp = post_json_owned(
        app.clone(),
        "/api/config/profiles/fetch-models",
        serde_json::json!({ "profileName": "mock-openai" }).to_string(),
    )
    .await;
    assert_eq!(fetch_resp.status(), StatusCode::OK);
    let fetched: astrcode_protocol::http::FetchProfileModelsResponseDto =
        serde_json::from_slice(&body_bytes(fetch_resp).await).unwrap();
    assert_eq!(fetched.models.len(), 2);
    assert_eq!(fetched.models[0].id, "gpt-4.1");
    assert_eq!(fetched.models[1].id, "o3-mini");

    let test_resp = post_json_owned(
        app,
        "/api/models/test",
        serde_json::json!({
            "profileName": "mock-openai",
            "modelId": "gpt-4.1"
        })
        .to_string(),
    )
    .await;
    assert_eq!(test_resp.status(), StatusCode::OK);
    let test_result: astrcode_protocol::http::ModelTestResponseDto =
        serde_json::from_slice(&body_bytes(test_resp).await).unwrap();
    assert!(
        test_result.success,
        "unexpected failure: {}",
        test_result.message
    );
    assert!(test_result.message.starts_with("ok ("));

    upstream_task.abort();
}

#[tokio::test]
async fn web_search_config_route_persists_deepseek_and_preserves_fetch_settings() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let config_path = runtime.config_manager().config_store().path().to_path_buf();
    fs::write(
        &config_path,
        r#"[extensions.astrcode-web-tools.fetch]
cacheTtlSecs = 600
"#,
    )
    .unwrap();
    let app = router(Arc::clone(&runtime));
    let reload_resp = post_json(app.clone(), "/api/config/reload", "{}").await;
    assert_eq!(reload_resp.status(), StatusCode::OK);

    let core_config = get_json::<serde_json::Value>(app.clone(), "/api/config").await;
    assert!(
        core_config.get("webSearch").is_none(),
        "GET /api/config must not expose plugin-owned webSearch config"
    );
    assert!(
        core_config.get("channels").is_none(),
        "GET /api/config must not expose plugin-owned channels config"
    );
    let legacy_web_search = post_json(app.clone(), "/api/config/web-search", "{}").await;
    assert_eq!(legacy_web_search.status(), StatusCode::NOT_FOUND);
    let legacy_channels = post_json(app.clone(), "/api/config/channels", "{}").await;
    assert_eq!(legacy_channels.status(), StatusCode::NOT_FOUND);

    let initial =
        get_json::<serde_json::Value>(app.clone(), "/api/extensions/astrcode-web-tools/config")
            .await;
    assert_eq!(initial["provider"], "duckduckgo");
    assert_eq!(initial["defaultMaxResults"], 5);
    assert_eq!(initial["requestTimeoutSecs"], 30);

    let invalid_max = post_json_owned(
        app.clone(),
        "/api/extensions/astrcode-web-tools/config",
        serde_json::json!({ "provider": "duckduckgo", "defaultMaxResults": 25 }).to_string(),
    )
    .await;
    assert_eq!(invalid_max.status(), StatusCode::BAD_REQUEST);

    let invalid_timeout = post_json_owned(
        app.clone(),
        "/api/extensions/astrcode-web-tools/config",
        serde_json::json!({ "provider": "duckduckgo", "requestTimeoutSecs": 0 }).to_string(),
    )
    .await;
    assert_eq!(invalid_timeout.status(), StatusCode::BAD_REQUEST);

    let body = serde_json::json!({
        "provider": "deepseek",
        "deepseekApiKey": "sk-deepseek-search",
        "deepseekApiKeyEnv": "CUSTOM_DEEPSEEK_SEARCH_KEY",
        "defaultMaxResults": 8,
        "requestTimeoutSecs": 45
    })
    .to_string();
    let response = post_json_owned(
        app.clone(),
        "/api/extensions/astrcode-web-tools/config",
        body,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let save_body: serde_json::Value = serde_json::from_slice(&body_bytes(response).await).unwrap();
    assert_eq!(save_body["success"], true);
    assert_eq!(save_body["config"]["provider"], "deepseek");
    assert_eq!(save_body["config"]["hasDeepseekApiKey"], true);
    assert!(save_body["config"].get("deepseekApiKey").is_none());

    let updated =
        get_json::<serde_json::Value>(app.clone(), "/api/extensions/astrcode-web-tools/config")
            .await;
    assert_eq!(updated["provider"], "deepseek");
    assert_eq!(updated["hasDeepseekApiKey"], true);
    assert_eq!(updated["deepseekApiKeyEnv"], "CUSTOM_DEEPSEEK_SEARCH_KEY");
    assert_eq!(updated["defaultMaxResults"], 8);
    assert_eq!(updated["requestTimeoutSecs"], 45);
    assert!(
        updated.get("deepseekApiKey").is_none(),
        "secret API key must not be echoed in GET /api/extensions/astrcode-web-tools/config"
    );

    let raw = runtime.config_manager().raw_config_snapshot();
    let web_tools = &raw.extensions.as_ref().unwrap()["astrcode-web-tools"];
    assert_eq!(web_tools["fetch"]["cacheTtlSecs"], 600);
    assert_eq!(web_tools["search"]["provider"], "deepseek");
    assert_eq!(web_tools["search"]["deepseekApiKey"], "sk-deepseek-search");

    // Empty apiKey keeps existing secret; clear flag removes it.
    let keep_key_body = serde_json::json!({
        "provider": "deepseek",
        "deepseekApiKeyEnv": ""
    })
    .to_string();
    let response = post_json_owned(
        app.clone(),
        "/api/extensions/astrcode-web-tools/config",
        keep_key_body,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let raw = runtime.config_manager().raw_config_snapshot();
    let search = &raw.extensions.as_ref().unwrap()["astrcode-web-tools"]["search"];
    assert_eq!(search["deepseekApiKey"], "sk-deepseek-search");
    assert!(search.get("deepseekApiKeyEnv").is_none());

    let clear_key_body = serde_json::json!({
        "provider": "deepseek",
        "clearDeepseekApiKey": true
    })
    .to_string();
    let response = post_json_owned(
        app.clone(),
        "/api/extensions/astrcode-web-tools/config",
        clear_key_body,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let raw = runtime.config_manager().raw_config_snapshot();
    let search = &raw.extensions.as_ref().unwrap()["astrcode-web-tools"]["search"];
    assert!(search.get("deepseekApiKey").is_none());

    // Web-tools owns its own workbench UI assets under /api/extensions/astrcode-web-tools/ui/*.
    let ui_html = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/extensions/astrcode-web-tools/ui/index.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ui_html.status(), StatusCode::OK);
    let csp = ui_html
        .headers()
        .get(axum::http::header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("/api/extensions/astrcode-web-tools/ui/"));

    let ui_js = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/extensions/astrcode-web-tools/ui/app.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ui_js.status(), StatusCode::OK);
}

#[tokio::test]
async fn coding_and_memory_extension_config_and_ui_routes_work() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));

    // 1. astrcode-coding (default enabled): config CRUD, validation, and self-hosted UI assets.
    let coding_initial =
        get_json::<serde_json::Value>(app.clone(), "/api/extensions/astrcode-coding/config").await;
    assert_eq!(coding_initial["enabled"], true);
    assert_eq!(coding_initial["maxShellTimeoutSecs"], 600);
    assert!(coding_initial.get("shellTimeoutSecs").is_none());

    for invalid in [
        r#"{"shellTimeoutSecs":0}"#,
        r#"{"shellTimeoutSecs":601}"#,
        r#"{"unknownField":true}"#,
    ] {
        let resp = post_json(
            app.clone(),
            "/api/extensions/astrcode-coding/config",
            invalid,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{invalid}");
    }

    let coding_saved = post_json(
        app.clone(),
        "/api/extensions/astrcode-coding/config",
        r#"{"shellTimeoutSecs":180}"#,
    )
    .await;
    assert_eq!(coding_saved.status(), StatusCode::OK);
    let coding_saved_json: serde_json::Value =
        serde_json::from_slice(&body_bytes(coding_saved).await).unwrap();
    assert_eq!(coding_saved_json["success"], true);
    assert_eq!(coding_saved_json["config"]["shellTimeoutSecs"], 180);
    assert!(coding_saved_json.get("warning").is_none());

    let coding_cleared = post_json(
        app.clone(),
        "/api/extensions/astrcode-coding/config",
        r#"{"clearShellTimeoutSecs":true}"#,
    )
    .await;
    assert_eq!(coding_cleared.status(), StatusCode::OK);
    let coding_cleared_json: serde_json::Value =
        serde_json::from_slice(&body_bytes(coding_cleared).await).unwrap();
    assert!(
        coding_cleared_json["config"]
            .get("shellTimeoutSecs")
            .is_none()
    );

    let coding_html = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/extensions/astrcode-coding/ui/index.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(coding_html.status(), StatusCode::OK);
    let coding_csp = coding_html
        .headers()
        .get(axum::http::header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(coding_csp.contains("/api/extensions/astrcode-coding/ui/"));

    let coding_js = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/extensions/astrcode-coding/ui/app.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(coding_js.status(), StatusCode::OK);

    // 2. astrcode.memory (default disabled): configurable while disabled, partial merge,
    //    validation, and self-hosted UI assets once enabled.
    let mem_initial =
        get_json::<serde_json::Value>(app.clone(), "/api/extensions/astrcode.memory/config").await;
    assert_eq!(mem_initial["enabled"], false);
    assert_eq!(mem_initial["maxContexts"], 10);
    assert_eq!(mem_initial["minProjectMemoryScore"], 0.35);

    for invalid in [
        r#"{"maxContexts":0}"#,
        r#"{"minProjectMemoryScore":1.5}"#,
        r#"{"unknownField":true}"#,
    ] {
        let resp = post_json(
            app.clone(),
            "/api/extensions/astrcode.memory/config",
            invalid,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{invalid}");
    }

    let mem_disabled_save = post_json(
        app.clone(),
        "/api/extensions/astrcode.memory/config",
        r#"{"maxContexts":20,"autoExtract":false}"#,
    )
    .await;
    assert_eq!(mem_disabled_save.status(), StatusCode::OK);
    let mem_disabled_json: serde_json::Value =
        serde_json::from_slice(&body_bytes(mem_disabled_save).await).unwrap();
    assert_eq!(mem_disabled_json["config"]["maxContexts"], 20);
    assert_eq!(mem_disabled_json["config"]["autoExtract"], false);
    assert!(
        mem_disabled_json["warning"]
            .as_str()
            .is_some_and(|w| w.contains("disabled"))
    );

    let mem_partial = post_json(
        app.clone(),
        "/api/extensions/astrcode.memory/config",
        r#"{"enabled":true,"maxInjectedMemoryChars":2048}"#,
    )
    .await;
    assert_eq!(mem_partial.status(), StatusCode::OK);
    let mem_partial_json: serde_json::Value =
        serde_json::from_slice(&body_bytes(mem_partial).await).unwrap();
    assert_eq!(mem_partial_json["config"]["enabled"], true);
    assert_eq!(mem_partial_json["config"]["maxContexts"], 20);
    assert_eq!(mem_partial_json["config"]["autoExtract"], false);
    assert_eq!(mem_partial_json["config"]["maxInjectedMemoryChars"], 2048);
    assert!(mem_partial_json.get("warning").is_none());

    let mem_html = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/extensions/astrcode.memory/ui/index.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mem_html.status(), StatusCode::OK);
    let mem_csp = mem_html
        .headers()
        .get(axum::http::header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(mem_csp.contains("/api/extensions/astrcode.memory/ui/"));

    let mem_js = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/extensions/astrcode.memory/ui/app.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mem_js.status(), StatusCode::OK);
}

#[tokio::test]
async fn channels_config_routes_persist_validate_redact_secrets_and_support_partial_updates() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));

    let initial_channels =
        get_json::<serde_json::Value>(app.clone(), "/api/extensions/astrcode-channels/config")
            .await;
    assert_eq!(initial_channels["enabled"], false);
    assert_eq!(initial_channels["qqOfficial"]["hasAppId"], false);
    assert_eq!(initial_channels["qqOfficial"]["hasClientSecret"], false);

    // Reject invalid config via extension's `validate_config` (enabled official bot without creds).
    let invalid_resp = post_json_owned(
        app.clone(),
        "/api/extensions/astrcode-channels/config",
        serde_json::json!({
            "qqOfficial": { "enabled": true }
        })
        .to_string(),
    )
    .await;
    assert_eq!(invalid_resp.status(), StatusCode::BAD_REQUEST);

    // Save qqOfficial settings while extension remains disabled -> succeeds with helpful warning
    // and never echoes clientSecret.
    let save_official = post_json_owned(
        app.clone(),
        "/api/extensions/astrcode-channels/config",
        serde_json::json!({
            "qqOfficial": {
                "enabled": true,
                "mode": "webhook",
                "appId": "102000123",
                "clientSecret": "super-official-secret",
                "sandbox": true,
                "allowedUserIds": [" user-1 ", "user-1", ""],
                "allowedGroupIds": ["group-1"],
                "wakePrefixes": [" !ai "]
            }
        })
        .to_string(),
    )
    .await;
    assert_eq!(save_official.status(), StatusCode::OK);
    let save_body: serde_json::Value =
        serde_json::from_slice(&body_bytes(save_official).await).unwrap();
    assert_eq!(save_body["success"], true);
    assert!(
        save_body["warning"]
            .as_str()
            .is_some_and(|w| w.contains("disabled"))
    );
    assert_eq!(save_body["config"]["enabled"], false);
    assert_eq!(save_body["config"]["qqOfficial"]["enabled"], true);
    assert_eq!(save_body["config"]["qqOfficial"]["appId"], "102000123");
    assert_eq!(save_body["config"]["qqOfficial"]["hasAppId"], true);
    assert_eq!(save_body["config"]["qqOfficial"]["hasClientSecret"], true);
    assert_eq!(save_body["config"]["qqOfficial"]["sandbox"], true);
    assert_eq!(
        save_body["config"]["qqOfficial"]["allowedUserIds"],
        serde_json::json!(["user-1"])
    );
    assert_eq!(
        save_body["config"]["qqOfficial"]["wakePrefixes"],
        serde_json::json!(["!ai"])
    );
    assert!(
        save_body["config"]["qqOfficial"]
            .get("clientSecret")
            .is_none(),
        "plaintext clientSecret must never be returned in HTTP DTO"
    );

    let after_get =
        get_json::<serde_json::Value>(app.clone(), "/api/extensions/astrcode-channels/config")
            .await;
    assert_eq!(after_get["qqOfficial"]["hasClientSecret"], true);
    assert!(after_get["qqOfficial"].get("clientSecret").is_none());

    // Partial update of qq leaves qqOfficial secret & settings intact.
    let save_qq = post_json_owned(
        app.clone(),
        "/api/extensions/astrcode-channels/config",
        serde_json::json!({
            "qq": {
                "enabled": false,
                "mode": "reverseWs",
                "accessToken": "qq-ws-token"
            }
        })
        .to_string(),
    )
    .await;
    assert_eq!(save_qq.status(), StatusCode::OK);
    let raw = runtime.config_manager().raw_config_snapshot();
    let channels_raw = &raw.extensions.as_ref().unwrap()["astrcode-channels"];
    assert_eq!(
        channels_raw["qqOfficial"]["clientSecret"],
        "super-official-secret"
    );
    assert_eq!(channels_raw["qq"]["accessToken"], "qq-ws-token");

    // Clear qqOfficial clientSecret explicitly fails if qqOfficial stays enabled;
    // disabling qqOfficial in the same request allows clearing it cleanly.
    let clear_resp = post_json_owned(
        app.clone(),
        "/api/extensions/astrcode-channels/config",
        serde_json::json!({
            "qqOfficial": {
                "enabled": false,
                "clearClientSecret": true
            }
        })
        .to_string(),
    )
    .await;
    assert_eq!(clear_resp.status(), StatusCode::OK);
    let clear_body: serde_json::Value =
        serde_json::from_slice(&body_bytes(clear_resp).await).unwrap();
    assert_eq!(clear_body["config"]["qqOfficial"]["hasClientSecret"], false);
    let raw = runtime.config_manager().raw_config_snapshot();
    assert!(
        raw.extensions.as_ref().unwrap()["astrcode-channels"]["qqOfficial"]
            .get("clientSecret")
            .is_none()
    );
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
            ..Default::default()
        })
        .await
        .expect("bootstrap_with should succeed"),
    );
    let app = router(Arc::clone(&runtime));

    // Reserve an ephemeral free port for the QQ Official webhook listener.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let webhook_port = listener.local_addr().unwrap().port();
    drop(listener);

    let enable_resp = post_json_owned(
        app.clone(),
        "/api/extensions/astrcode-channels/config",
        serde_json::json!({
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
        })
        .to_string(),
    )
    .await;
    let (enable_status, enable_raw_body) = response_status_and_body(enable_resp).await;
    assert_eq!(
        enable_status,
        StatusCode::OK,
        "unexpected enable response: {enable_raw_body}"
    );
    let enable_body: serde_json::Value = serde_json::from_str(&enable_raw_body).unwrap();
    assert!(enable_body.get("warning").is_none());

    let poll_listening = || {
        let app = app.clone();
        async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
            loop {
                let status = get_json::<serde_json::Value>(
                    app.clone(),
                    "/api/extensions/astrcode-channels/status",
                )
                .await;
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

    let initial_status = poll_listening().await;
    assert_eq!(
        initial_status["qqOfficial"]["webhookEndpoint"],
        format!("http://127.0.0.1:{webhook_port}/qq/webhook")
    );

    // Hot-reload on the SAME listenPort -> bind_tcp_listener_with_retry recovers cleanly from
    // transient AddrInUse while the retiring generation stops.
    let reload_resp = post_json_owned(
        app.clone(),
        "/api/extensions/astrcode-channels/config",
        serde_json::json!({
            "qqOfficial": {
                "allowedUserIds": ["user-open-after-reload"]
            }
        })
        .to_string(),
    )
    .await;
    assert_eq!(reload_resp.status(), StatusCode::OK);

    let reloaded_status = poll_listening().await;
    assert_eq!(
        reloaded_status["qqOfficial"]["webhookEndpoint"],
        format!("http://127.0.0.1:{webhook_port}/qq/webhook")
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

    let sessions =
        get_json::<serde_json::Value>(app.clone(), "/api/extensions/astrcode-channels/sessions")
            .await;
    assert_eq!(sessions["sessions"], serde_json::json!([]));

    let rejected =
        get_json::<serde_json::Value>(app.clone(), "/api/extensions/astrcode-channels/rejected")
            .await;
    assert_eq!(rejected["rejected"], serde_json::json!([]));

    // Disable extension so listener is torn down cleanly.
    let disable_resp = post_json_owned(
        app.clone(),
        "/api/extensions/astrcode-channels/config",
        serde_json::json!({ "enabled": false }).to_string(),
    )
    .await;
    assert_eq!(disable_resp.status(), StatusCode::OK);

    let after_disable = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/extensions/astrcode-channels/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(after_disable.status(), StatusCode::NOT_FOUND);

    shutdown_extensions_for_test(&runtime).await;
}

#[tokio::test]
async fn concurrent_prompt_accepts_one_and_queues_one() {
    let runtime = runtime(Arc::new(PendingLlm)).await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;
    let prompt_uri = format!("/api/sessions/{session_id}/prompt");

    let first = post_json(app.clone(), &prompt_uri, r#"{"text":"first"}"#);
    let second = post_json(app, &prompt_uri, r#"{"text":"second"}"#);

    let (first, second) = tokio::join!(first, second);
    let statuses = [first.status(), second.status()];

    // input queuing: one Accepted, one Handled (queued for next turn)
    assert!(statuses.contains(&StatusCode::OK));
    assert!(statuses.iter().all(|&s| s == StatusCode::OK));

    let first_body = to_bytes(first.into_body(), 4096).await.unwrap();
    let second_body = to_bytes(second.into_body(), 4096).await.unwrap();
    let bodies = [first_body, second_body];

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
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let attachment_session_id = create_session(app.clone()).await;
    let attachment_prompt_uri = format!("/api/sessions/{attachment_session_id}/prompt");
    let valid_attachment_body = serde_json::json!({
        "text": "",
        "attachments": [{
            "filename": "large.txt",
            "content": "x".repeat(MAX_EXTENSION_HTTP_BODY_BYTES + 1),
            "mediaType": "text/plain"
        }]
    })
    .to_string();

    let accepted =
        post_json_owned(app.clone(), &attachment_prompt_uri, valid_attachment_body).await;
    assert_eq!(accepted.status(), StatusCode::OK);

    // 10 MiB 原始图片 Base64 后为线缆上限；编码膨胀不能被误判为超限。
    let image_session_id = create_session(app.clone()).await;
    let image_prompt_uri = format!("/api/sessions/{image_session_id}/prompt");
    let image_body = serde_json::json!({
        "text": "describe",
        "attachments": [{
            "filename": "limit.png",
            "content": base64::engine::general_purpose::STANDARD
                .encode(vec![0_u8; MAX_ATTACHMENT_CONTENT_BYTES]),
            "mediaType": "image/png"
        }]
    })
    .to_string();
    let image_accepted = post_json_owned(app.clone(), &image_prompt_uri, image_body).await;
    assert_eq!(image_accepted.status(), StatusCode::OK);

    let oversized_session_id = create_session(app.clone()).await;
    let oversized_prompt_uri = format!("/api/sessions/{oversized_session_id}/prompt");
    let body = serde_json::json!({
        "text": "x".repeat(MAX_PROMPT_TEXT_BYTES + 1)
    })
    .to_string();

    let response = post_json_owned(app, &oversized_prompt_uri, body).await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn prompt_route_resizes_large_image_before_persisting_user_message() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;
    let prompt_uri = format!("/api/sessions/{session_id}/prompt");

    let image = image::RgbaImage::from_pixel(3_000, 2_000, image::Rgba([180, 90, 40, 255]));
    let mut png = Vec::new();
    image
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let body = serde_json::json!({
        "text": "describe",
        "attachments": [{
            "filename": "large.png",
            "content": base64::engine::general_purpose::STANDARD.encode(png),
            "mediaType": "image/png"
        }]
    })
    .to_string();
    let response = post_json_owned(app.clone(), &prompt_uri, body).await;
    assert_eq!(response.status(), StatusCode::OK);

    let events = runtime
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

    let stored_bytes = runtime
        .event_store()
        .read_session_blob(&SessionId::new(&session_id), &blob_ref.blob_id)
        .await
        .unwrap();
    assert_eq!(stored_bytes.len() as u64, blob_ref.byte_len);
    let stored = image::load_from_memory(&stored_bytes).unwrap();
    assert!(stored.width() <= 2_048);
    assert!(stored.height() <= 2_048);

    // Direct blob route serves the exact content-addressed bytes.
    let blob_uri = format!("/api/sessions/{session_id}/blobs/{}", blob_ref.blob_id);
    let blob_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(&blob_uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(blob_response.status(), StatusCode::OK);
    assert_eq!(
        blob_response
            .headers()
            .get(axum::http::header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|value| value.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(body_bytes(blob_response).await, stored_bytes);

    // Invalid blob IDs must be rejected with 400 Bad Request at the HTTP boundary.
    let invalid_blob_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_id}/blobs/not-a-valid-blob"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(invalid_blob_response.status(), StatusCode::BAD_REQUEST);

    // Timeline route hydrates the attachment for Web UI rendering.
    let items_uri = format!("/api/sessions/{session_id}/conversation/items");
    let items_dto: ConversationItemsPageResponseDto = get_json(app, &items_uri).await;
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
    let runtime = runtime(Arc::new(PendingLlm)).await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;

    let prompt_uri = format!("/api/sessions/{session_id}/prompt");
    let inject_uri = format!("/api/sessions/{session_id}/inject");
    let idle_inject = post_json(app.clone(), &inject_uri, r#"{"text":"too early"}"#).await;
    assert_eq!(idle_inject.status(), StatusCode::NOT_FOUND);
    let _first = post_json(app.clone(), &prompt_uri, r#"{"text":"first"}"#).await;

    // 3 MiB padding 超过 axum 默认 2 MiB body limit，确保 inject 路由带上了 prompt 同款上限。
    // 附件本身用 1x1 PNG，避免测试把时间花在图片解码上。
    let inject_body = serde_json::json!({
        "text": "steer me",
        "padding": "p".repeat(3 * 1024 * 1024),
        "attachments": [{
            "filename": "steer.png",
            "content": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
            "mediaType": "image/png"
        }]
    })
    .to_string();
    let inject = post_json_owned(app, &inject_uri, inject_body).await;
    assert_eq!(inject.status(), StatusCode::OK);
    let body: PromptSubmitResponse = serde_json::from_slice(&body_bytes(inject).await).unwrap();
    assert!(matches!(
        body,
        PromptSubmitResponse::Handled { message, .. }
            if message == "injected into active turn"
    ));

    let events = runtime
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
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;

    let state = get_json::<ConversationStateResponseDto>(
        app.clone(),
        &format!("/api/sessions/{session_id}/conversation/state"),
    )
    .await;
    assert_eq!(state.session_id, session_id);
    assert_eq!(state.cursor.value, "0");
    assert!(state.transient_blocks.is_empty());

    let stream_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_id}/stream"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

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
        app,
        &format!("/api/sessions/{session_id}/prompt"),
        r#"{"text":"hello"}"#,
    )
    .await;
    assert_eq!(accepted.status(), StatusCode::OK);

    let body = read_sse_until(stream_body, "finalizeBlock").await;
    assert!(body.contains("conversation"));
    assert!(body.contains("hello"));
    assert!(body.contains("hello from http"));
    assert!(body.contains(r#""status":"complete""#));

    let after_app = router(runtime);
    let after = get_json::<ConversationItemsPageResponseDto>(
        after_app,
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
    let mut first_record: serde_json::Value =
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
    let listing = get_json::<SessionListResponseDto>(app.clone(), "/api/sessions").await;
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
            let response = app
                .clone()
                .oneshot(Request::get(uri.as_str()).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{uri}");
            let error: ConversationErrorEnvelopeDto =
                serde_json::from_slice(&body_bytes(response).await).unwrap();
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

    let user_msg = |session_id: &SessionId, text: &str| {
        DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::UserMessage {
                message_id: new_message_id(),
                text: text.into(),
                attachments: vec![],
                accepted_seq: None,
            },
        )
    };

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
            user_msg(&root_a, "设计 SQLite 索引方案"),
            user_msg(&root_a, "后续补充：支持中文检索与分页"),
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
            user_msg(&root_b, "修复句柄释放问题"),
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
        .append_events_and_sync(vec![user_msg(&child_a, "子任务验证 SQLite 检索")])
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

    // 默认无参数仅返回根会话，并上报 totalCount / hasMore / corruptLogCount
    let default_list = get_json::<SessionListResponseDto>(app.clone(), "/api/sessions").await;
    assert_eq!(default_list.total_count, 2);
    assert!(!default_list.has_more);
    assert_eq!(default_list.corrupt_log_count, 1);
    assert_eq!(ids(&default_list), vec!["http-root-a", "http-root-b"]);

    // 中文 FTS5 trigram 命中非首条消息正文（"中文检索"），且保留坏日志诊断计数
    let chinese_fts = get_json::<SessionListResponseDto>(
        app.clone(),
        "/api/sessions?q=%E4%B8%AD%E6%96%87%E6%A3%80%E7%B4%A2",
    )
    .await;
    assert_eq!(chinese_fts.total_count, 1);
    assert!(!chinese_fts.has_more);
    assert_eq!(chinese_fts.corrupt_log_count, 1);
    assert_eq!(ids(&chinese_fts), vec!["http-root-a"]);

    // 中英文多词 AND + includeSubagents=true（"SQLITE 检索"）
    let with_subagents = get_json::<SessionListResponseDto>(
        app.clone(),
        "/api/sessions?q=SQLITE+%E6%A3%80%E7%B4%A2&includeSubagents=true",
    )
    .await;
    assert_eq!(with_subagents.total_count, 2);
    assert!(!with_subagents.has_more);
    assert_eq!(ids(&with_subagents), vec!["http-child-a", "http-root-a"]);

    // 按父会话 ID 过滤子会话
    let by_parent = get_json::<SessionListResponseDto>(
        app.clone(),
        "/api/sessions?parentSessionId=http-root-a",
    )
    .await;
    assert_eq!(by_parent.total_count, 1);
    assert_eq!(ids(&by_parent), vec!["http-child-a"]);

    // 按 workingDir + modelId + phase 组合过滤
    let structured = get_json::<SessionListResponseDto>(
        app.clone(),
        "/api/sessions?workingDir=%2Frepo-beta&modelId=gpt-5&phase=thinking",
    )
    .await;
    assert_eq!(structured.total_count, 1);
    assert_eq!(ids(&structured), vec!["http-root-b"]);

    // 分页遵循 updated_at DESC 顺序并精确返回 totalCount / hasMore / limit=0
    let page0 =
        get_json::<SessionListResponseDto>(app.clone(), "/api/sessions?limit=1&offset=0").await;
    let page1 =
        get_json::<SessionListResponseDto>(app.clone(), "/api/sessions?limit=1&offset=1").await;
    let count_only = get_json::<SessionListResponseDto>(app.clone(), "/api/sessions?limit=0").await;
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
    let invalid = app
        .clone()
        .oneshot(
            Request::get("/api/sessions?phase=not_a_phase")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn conversation_timeline_pages_history_without_expanding_the_legacy_snapshot_contract() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;
    let session_id_value = SessionId::new(&session_id);

    for index in 1..=3 {
        let turn_id = new_turn_id();
        runtime
            .event_store()
            .append_events(vec![
                DurableEvent::turn(
                    session_id_value.clone(),
                    turn_id.clone(),
                    DurableEventPayload::TurnStarted,
                ),
                DurableEvent::turn(
                    session_id_value.clone(),
                    turn_id.clone(),
                    DurableEventPayload::UserMessage {
                        message_id: new_message_id(),
                        text: format!("user-{index}"),
                        attachments: Vec::new(),
                        accepted_seq: None,
                    },
                ),
                DurableEvent::turn(
                    session_id_value.clone(),
                    turn_id.clone(),
                    DurableEventPayload::AssistantMessage {
                        message_id: new_message_id(),
                        text: format!("assistant-{index}"),
                        reasoning_content: None,
                        thinking_blocks: Vec::new(),
                        outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
                    },
                ),
                DurableEvent::turn(
                    session_id_value.clone(),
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

    let state = get_json::<ConversationStateResponseDto>(
        app.clone(),
        &format!("/api/sessions/{session_id}/conversation/state"),
    )
    .await;
    assert_eq!(state.cursor.value, "12");
    assert!(state.transient_blocks.is_empty());

    let latest = get_json::<ConversationItemsPageResponseDto>(
        app.clone(),
        &format!("/api/sessions/{session_id}/conversation/items?limit=2"),
    )
    .await;
    assert_eq!(visible_texts(&latest.items), ["user-3", "assistant-3"]);
    assert!(latest.has_older);
    let older_cursor = latest.older_cursor.unwrap().value;

    let older = get_json::<ConversationItemsPageResponseDto>(
        app.clone(),
        &format!("/api/sessions/{session_id}/conversation/items?limit=2&before={older_cursor}"),
    )
    .await;
    assert_eq!(visible_texts(&older.items), ["user-2", "assistant-2"]);
    assert!(older.has_older);

    let forked = post_json_owned(
        app.clone(),
        &format!("/api/sessions/{session_id}/fork"),
        "{}".into(),
    )
    .await;
    let forked_id = serde_json::from_slice::<CreateSessionResponseDto>(&body_bytes(forked).await)
        .unwrap()
        .session_id;
    let forked_latest = get_json::<ConversationItemsPageResponseDto>(
        app.clone(),
        &format!("/api/sessions/{forked_id}/conversation/items?limit=2"),
    )
    .await;
    assert_eq!(
        visible_texts(&forked_latest.items),
        ["user-3", "assistant-3"]
    );
    assert!(forked_latest.has_older);
    let forked_older = get_json::<ConversationItemsPageResponseDto>(
        app.clone(),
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
async fn prompt_stream_returns_control_to_idle_when_turn_finishes() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;

    let stream_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_id}/stream"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let accepted = post_json(
        app,
        &format!("/api/sessions/{session_id}/prompt"),
        r#"{"text":"hello"}"#,
    )
    .await;
    assert_eq!(accepted.status(), StatusCode::OK);

    let body = read_sse_until(stream_response.into_body(), r#""phase":"idle""#).await;
    assert!(body.contains(r#""canSubmitPrompt":true"#));
    assert!(body.contains(r#""canRequestCompact":true"#));
}

#[tokio::test]
async fn replay_keeps_buffered_unfinished_output_and_discards_settled_text() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let (app, events) = router_with_event_bus(ServerApp::new(Arc::clone(&runtime)));
    let session_id = create_session(app.clone()).await;
    let sid = SessionId::from(session_id.clone());
    runtime
        .event_store()
        .append_event(DurableEvent::new(
            sid.clone(),
            Some("old-turn".into()),
            DurableEventPayload::AssistantMessage {
                message_id: "settled-message".into(),
                text: "durable answer".into(),
                reasoning_content: None,
                thinking_blocks: Vec::new(),
                outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
            },
        ))
        .await
        .unwrap();
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_id}/stream?cursor=0"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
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
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let (app, events) = router_with_event_bus(ServerApp::new(Arc::clone(&runtime)));
    let session_id = create_session(app.clone()).await;
    let sid = SessionId::from(session_id.clone());
    let store = runtime.event_store();
    let accepted = store
        .append_event(DurableEvent::session(
            sid.clone(),
            DurableEventPayload::UserInputAccepted {
                input: astrcode_core::user_input::UserInput::text_only("pending"),
            },
        ))
        .await
        .unwrap();
    let request = |cursor| {
        Request::builder()
            .uri(format!("/api/sessions/{session_id}/stream?cursor={cursor}"))
            .body(Body::empty())
            .unwrap()
    };
    let response = app.clone().oneshot(request(0)).await.unwrap();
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
    let resumed = app.oneshot(request(accepted.seq)).await.unwrap();
    let replay = read_sse_until(resumed.into_body(), r#""phase":"idle""#).await;
    let deltas = replay
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|payload| serde_json::from_str::<serde_json::Value>(payload).unwrap())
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
async fn stream_preserves_global_updates_during_replay_drain() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;
    let sid = SessionId::from(session_id.clone());

    runtime
        .event_store()
        .append_event(DurableEvent::new(
            sid,
            None,
            DurableEventPayload::UserMessage {
                message_id: "missed-message".into(),
                text: "missed while reconnecting".into(),
                attachments: vec![],
                accepted_seq: None,
            },
        ))
        .await
        .unwrap();

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_id}/stream?cursor=0"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let reload = post_json(app, "/api/extensions/reload", "{}").await;
    assert_eq!(reload.status(), StatusCode::OK);

    let body = read_sse_until(response.into_body(), "extensionRegistryChanged").await;
    assert!(body.contains("missed while reconnecting"));
    assert!(body.contains("extensionRegistryChanged"));
}

#[tokio::test]
async fn config_reload_emits_extension_registry_changed_on_stream() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_id}/stream?cursor=0"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let reload = post_json(app, "/api/config/reload", "{}").await;
    assert_eq!(reload.status(), StatusCode::OK);

    let body = read_sse_until(response.into_body(), "extensionRegistryChanged").await;
    assert!(body.contains("extensionRegistryChanged"));
}

#[tokio::test]
async fn stream_preserves_ask_user_events_during_replay_drain() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let (app, events) = router_with_event_bus(ServerApp::new(Arc::clone(&runtime)));
    let session_id = create_session(app.clone()).await;
    let sid = SessionId::from(session_id.clone());

    runtime
        .event_store()
        .append_event(DurableEvent::new(
            sid,
            None,
            DurableEventPayload::UserMessage {
                message_id: "missed-message".into(),
                text: "missed while reconnecting".into(),
                attachments: vec![],
                accepted_seq: None,
            },
        ))
        .await
        .unwrap();

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_id}/stream?cursor=0"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // 其他会话的 ask-user 问题在 replay 期间降临：跨会话广播经全局通知通道送达，
    // drain 必须保留而不是丢弃。
    events.publish_event(Arc::new(
        LiveEvent::new(
            SessionId::from("other-session"),
            None,
            LiveEventPayload::CustomEvent(CustomEventData {
                extension_id: "astrcode-ask-user".into(),
                event_type: "ask_user.pending".into(),
                schema_version: 1,
                audience: astrcode_core::event::CustomEventAudience::Global,
                causation_id: None,
                cascade_depth: 0,
                payload: serde_json::json!({ "callId": "call-1" }),
            }),
        )
        .into(),
    ));

    let body = read_sse_until(response.into_body(), "ask_user.pending").await;
    assert!(body.contains("missed while reconnecting"));
    assert!(body.contains("ask_user.pending"));
    assert!(body.contains("call-1"));
}

#[tokio::test]
async fn stream_suppresses_current_session_ask_user_global_copy() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let (app, events) = router_with_event_bus(ServerApp::new(Arc::clone(&runtime)));
    let session_id = create_session(app.clone()).await;

    let response = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_id}/stream"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let mut body = response.into_body();
    tokio::time::timeout(Duration::from_secs(1), body.frame())
        .await
        .expect("SSE connection comment should be immediate")
        .expect("SSE body should stay open")
        .unwrap();

    events.publish_event(Arc::new(
        LiveEvent::new(
            SessionId::from(session_id),
            None,
            LiveEventPayload::CustomEvent(CustomEventData {
                extension_id: "astrcode-ask-user".into(),
                event_type: "ask_user.pending".into(),
                schema_version: 1,
                audience: astrcode_core::event::CustomEventAudience::Global,
                causation_id: None,
                cascade_depth: 0,
                payload: serde_json::json!({ "callId": "current-session-call" }),
            }),
        )
        .into(),
    ));

    let first = tokio::time::timeout(Duration::from_secs(1), body.frame())
        .await
        .expect("current-session event should be delivered")
        .expect("SSE body should stay open")
        .unwrap();
    let first = std::str::from_utf8(first.data_ref().unwrap()).unwrap();
    assert_eq!(first.matches("current-session-call").count(), 1);

    let duplicate = tokio::time::timeout(Duration::from_millis(250), body.frame()).await;
    assert!(duplicate.is_err(), "global copy should not be delivered");
}

#[tokio::test]
async fn event_consumer_http_control_reports_pending_events_and_updates_persisted_state() {
    let runtime = runtime_with_extensions(
        Arc::new(immediate_llm()),
        vec![Arc::new(EventConsumerHttpExtension)],
    )
    .await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;
    runtime
        .event_store()
        .append_event(DurableEvent::session(
            SessionId::from(session_id.clone()),
            DurableEventPayload::CustomEvent(CustomEventData {
                extension_id: "producer".into(),
                event_type: "job.completed".into(),
                schema_version: 1,
                audience: astrcode_core::event::CustomEventAudience::Session,
                causation_id: None,
                cascade_depth: 0,
                payload: serde_json::json!({"jobId": "durable-job"}),
            }),
        ))
        .await
        .unwrap();
    let session_id = SessionId::from(session_id);
    for _ in 0..20 {
        runtime
            .event_store()
            .record_event_consumer_failure(
                &session_id,
                "event-consumer-http-test:producer:job.completed:v1",
                0,
                1,
                "injected failure",
                20,
            )
            .await
            .unwrap();
    }
    runtime
        .event_store()
        .append_event(DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::CustomEvent(CustomEventData {
                extension_id: "producer".into(),
                event_type: "job.completed".into(),
                schema_version: 1,
                audience: astrcode_core::event::CustomEventAudience::Session,
                causation_id: None,
                cascade_depth: 0,
                payload: serde_json::json!({"jobId": "pending-job"}),
            }),
        ))
        .await
        .unwrap();
    let session_id = session_id.to_string();

    let list = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_id}/event-consumers"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    let list: CustomEventConsumerListResponseDto =
        serde_json::from_slice(&body_bytes(list).await).unwrap();
    let consumer = list
        .consumers
        .iter()
        .find(|consumer| consumer.extension_id == "event-consumer-http-test")
        .unwrap();
    assert_eq!(consumer.pending_events, 1);
    assert!(!consumer.paused);
    assert_eq!(consumer.quarantined_events, 1);

    let control = |action: &str| {
        Request::builder()
            .method(Method::POST)
            .header(header::CONTENT_TYPE, "application/json")
            .uri(format!(
                "/api/sessions/{session_id}/event-consumers/control"
            ))
            .body(Body::from(format!(
                r#"{{"extensionId":"event-consumer-http-test","subscriptionId":"producer:job.completed","action":"{action}"}}"#
            )))
            .unwrap()
    };
    let paused = app.clone().oneshot(control("pause")).await.unwrap();
    let paused: CustomEventConsumerStatusDto =
        serde_json::from_slice(&body_bytes(paused).await).unwrap();
    assert!(paused.paused);
    assert_eq!(paused.pending_events, 1);

    let skipped = app
        .clone()
        .oneshot(control("skip_to_stream_head"))
        .await
        .unwrap();
    let skipped: CustomEventConsumerStatusDto =
        serde_json::from_slice(&body_bytes(skipped).await).unwrap();
    assert!(skipped.paused);
    assert_eq!(skipped.checkpoint, skipped.stream_head);
    assert_eq!(skipped.pending_events, 0);

    let resumed = app.oneshot(control("resume")).await.unwrap();
    let resumed: CustomEventConsumerStatusDto =
        serde_json::from_slice(&body_bytes(resumed).await).unwrap();
    assert!(!resumed.paused);
    assert_eq!(resumed.pending_events, 0);
}

#[tokio::test]
async fn stream_replays_events_after_snapshot_cursor() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;
    let sid = SessionId::from(session_id.clone());

    runtime
        .event_store()
        .append_event(DurableEvent::new(
            sid.clone(),
            None,
            DurableEventPayload::UserMessage {
                message_id: "snapshot-message".into(),
                text: "already in snapshot".into(),
                attachments: vec![],
                accepted_seq: None,
            },
        ))
        .await
        .unwrap();

    let state = get_json::<ConversationStateResponseDto>(
        app.clone(),
        &format!("/api/sessions/{session_id}/conversation/state"),
    )
    .await;
    let items = get_json::<ConversationItemsPageResponseDto>(
        app.clone(),
        &format!("/api/sessions/{session_id}/conversation/items"),
    )
    .await;
    assert_eq!(items.items.len(), 1);

    runtime
        .event_store()
        .append_event(DurableEvent::new(
            sid,
            None,
            DurableEventPayload::UserMessage {
                message_id: "missed-message".into(),
                text: "missed while connecting stream".into(),
                attachments: vec![],
                accepted_seq: None,
            },
        ))
        .await
        .unwrap();
    runtime
        .event_store()
        .append_event(DurableEvent::new(
            SessionId::from(session_id.clone()),
            None,
            DurableEventPayload::AssistantMessage {
                message_id: "missed-assistant".into(),
                text: "completed response after snapshot".into(),
                reasoning_content: None,
                thinking_blocks: Vec::new(),
                outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
            },
        ))
        .await
        .unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/sessions/{session_id}/stream?cursor={}",
                    state.cursor.value
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let body = read_sse_until(response.into_body(), "completed response after snapshot").await;
    assert!(body.contains("missed-message"));
    assert!(body.contains("completed response after snapshot"));
    assert!(!body.contains("already in snapshot"));
}

#[tokio::test]
async fn snapshot_and_replay_preserve_durable_errors() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;
    let sid = SessionId::from(session_id.clone());

    runtime
        .event_store()
        .append_event(DurableEvent::new(
            sid.clone(),
            None,
            DurableEventPayload::UserMessage {
                message_id: "before-failure".into(),
                text: "before failure".into(),
                attachments: vec![],
                accepted_seq: None,
            },
        ))
        .await
        .unwrap();
    let before = get_json::<ConversationStateResponseDto>(
        app.clone(),
        &format!("/api/sessions/{session_id}/conversation/state"),
    )
    .await;

    runtime
        .event_store()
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
    runtime
        .event_store()
        .append_event(DurableEvent::new(
            sid.clone(),
            None,
            DurableEventPayload::UserMessage {
                message_id: "after-failure".into(),
                text: "retry after failure".into(),
                attachments: vec![],
                accepted_seq: None,
            },
        ))
        .await
        .unwrap();
    runtime
        .event_store()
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

    let replay = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/sessions/{session_id}/stream?cursor={}",
                    before.cursor.value
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let replay_body = read_sse_until(replay.into_body(), "retry after failure").await;
    assert!(replay_body.contains(r#""kind":"error""#));
    assert!(
        replay_body.find("provider rejected").unwrap()
            < replay_body.find("retry after failure").unwrap()
    );

    let latest_state = get_json::<ConversationStateResponseDto>(
        app.clone(),
        &format!("/api/sessions/{session_id}/conversation/state"),
    )
    .await;
    assert!(
        latest_state.cursor.value.parse::<u64>().unwrap()
            > before.cursor.value.parse::<u64>().unwrap()
    );
    let latest_items = get_json::<ConversationItemsPageResponseDto>(
        app,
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
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;

    for cursor in ["invalid", "999999"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/api/sessions/{session_id}/stream?cursor={cursor}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let body = tokio::time::timeout(
            Duration::from_secs(1),
            to_bytes(response.into_body(), 64 * 1024),
        )
        .await
        .expect("rehydrate stream should close")
        .unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        assert!(body.contains("rehydrateRequired"));
    }
}

#[tokio::test]
async fn stream_replay_over_limit_requests_rehydrate_and_closes() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;
    let sid = SessionId::from(session_id.clone());

    for _ in 0..=1_000 {
        runtime
            .event_store()
            .append_event(DurableEvent::new(
                sid.clone(),
                None,
                DurableEventPayload::TurnStarted,
            ))
            .await
            .unwrap();
    }

    let response = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_id}/stream?cursor=0"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let body = tokio::time::timeout(
        Duration::from_secs(1),
        to_bytes(response.into_body(), 64 * 1024),
    )
    .await
    .expect("over-limit replay stream should close")
    .unwrap();
    let body = std::str::from_utf8(&body).unwrap();
    assert!(body.contains("rehydrateRequired"));
}

#[tokio::test]
async fn stream_ignores_events_from_other_sessions() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let session_a = create_session(app.clone()).await;
    let session_b = create_session(app.clone()).await;

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_a}/stream"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let session_b_prompt = post_json(
        app.clone(),
        &format!("/api/sessions/{session_b}/prompt"),
        r#"{"text":"from session b"}"#,
    )
    .await;
    assert_eq!(session_b_prompt.status(), StatusCode::OK);

    let session_a_prompt = post_json(
        app,
        &format!("/api/sessions/{session_a}/prompt"),
        r#"{"text":"from session a"}"#,
    )
    .await;
    assert_eq!(session_a_prompt.status(), StatusCode::OK);

    let body = read_sse_until(response.into_body(), "from session a").await;
    assert!(body.contains("from session a"));
    assert!(!body.contains("from session b"));
}

#[tokio::test]
async fn stream_projects_tracked_child_events_to_parent_stream() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let (app, events) = router_with_event_bus(ServerApp::new(Arc::clone(&runtime)));
    let session_id = create_session(app.clone()).await;
    let parent_sid = SessionId::from(session_id.clone());
    let child_sid = SessionId::from(format!("{session_id}-child"));
    let child_id = child_sid.to_string();

    runtime
        .event_store()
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

    let response = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_id}/stream"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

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
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;

    let body = get_json::<SlashCommandListResponseDto>(
        app.clone(),
        &format!("/api/sessions/{session_id}/commands"),
    )
    .await;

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

    let http_response = post_json(
        app.clone(),
        &format!("/api/sessions/{session_id}/commands/mode"),
        r#"{"arguments":""}"#,
    )
    .await;
    assert_eq!(http_response.status(), StatusCode::OK);
    let response: CommandInvokeResponse =
        serde_json::from_slice(&body_bytes(http_response).await).unwrap();
    match response {
        CommandInvokeResponse::Handled { message, .. } => {
            assert!(message.is_empty());
        },
        other => panic!("expected silent handled mode toggle, got {other:?}"),
    }

    let complete_response = post_json(
        app,
        &format!("/api/sessions/{session_id}/commands/mode/complete"),
        r#"{"argument":"","cursor":0}"#,
    )
    .await;
    assert_eq!(complete_response.status(), StatusCode::OK);
    let completion: CommandCompletionResponse =
        serde_json::from_slice(&body_bytes(complete_response).await).unwrap();
    assert!(completion.items.is_empty());
    assert!(!completion.truncated);
}

#[tokio::test]
async fn prompt_route_compact_returns_handled_and_rewrites_transcript() {
    let runtime = runtime(Arc::new(summary_llm())).await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;
    let sid = SessionId::from(session_id.clone());

    for text in ["one", "two", "three"] {
        runtime
            .event_store()
            .append_event(DurableEvent::new(
                sid.clone(),
                None,
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: text.into(),
                    attachments: vec![],
                    accepted_seq: None,
                },
            ))
            .await
            .unwrap();
        runtime
            .event_store()
            .append_event(DurableEvent::new(
                sid.clone(),
                None,
                DurableEventPayload::AssistantMessage {
                    message_id: new_message_id(),
                    text: format!("answer {text}"),
                    reasoning_content: None,
                    thinking_blocks: Vec::new(),
                    outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
                },
            ))
            .await
            .unwrap();
    }

    let response = post_json(
        app.clone(),
        &format!("/api/sessions/{session_id}/prompt"),
        r#"{"text":"/compact"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: PromptSubmitResponse = serde_json::from_slice(&body_bytes(response).await).unwrap();
    assert!(matches!(body, PromptSubmitResponse::Handled { .. }));

    let state = runtime
        .event_store()
        .session_read_model(&sid)
        .await
        .unwrap();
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
    let runtime = runtime(Arc::new(summary_llm())).await;
    let app = router(Arc::clone(&runtime));
    let fixture_dir = tempfile::tempdir().unwrap();
    let created = post_json_owned(
        app.clone(),
        "/api/sessions",
        serde_json::json!({ "workingDir": fixture_dir.path().to_string_lossy() }).to_string(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::OK);
    let session_id = serde_json::from_slice::<CreateSessionResponseDto>(&body_bytes(created).await)
        .unwrap()
        .session_id;
    let sid = SessionId::from(session_id.clone());
    let read_fixture = "post-compact-read-fixture.txt";
    fs::write(
        fixture_dir.path().join(read_fixture),
        "pub fn compact_restore_fixture() {}",
    )
    .unwrap();

    runtime
        .event_store()
        .append_event(DurableEvent::new(
            sid.clone(),
            None,
            DurableEventPayload::ToolCallRequested {
                provider_call_id: "read-call-1".to_owned(),
                call_id: "read-call-1".into(),
                tool_name: "read".into(),
                arguments: (serde_json::json!({ "path": read_fixture })).to_string(),
            },
        ))
        .await
        .unwrap();
    runtime
        .event_store()
        .append_event(DurableEvent::new(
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
        ))
        .await
        .unwrap();

    for text in ["one", "two", "three"] {
        runtime
            .event_store()
            .append_event(DurableEvent::new(
                sid.clone(),
                None,
                DurableEventPayload::UserMessage {
                    message_id: new_message_id(),
                    text: text.into(),
                    attachments: vec![],
                    accepted_seq: None,
                },
            ))
            .await
            .unwrap();
        runtime
            .event_store()
            .append_event(DurableEvent::new(
                sid.clone(),
                None,
                DurableEventPayload::AssistantMessage {
                    message_id: new_message_id(),
                    text: format!("answer {text}"),
                    reasoning_content: None,
                    thinking_blocks: Vec::new(),
                    outcome: astrcode_core::event::AssistantAttemptOutcome::Completed,
                },
            ))
            .await
            .unwrap();
    }

    let response = post_json(
        app.clone(),
        &format!("/api/sessions/{session_id}/compact"),
        r#"{}"#,
    )
    .await;
    let status = response.status();
    let response_body = body_bytes(response).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "compact response: {}",
        String::from_utf8_lossy(&response_body)
    );
    let body: CompactSessionResponse = serde_json::from_slice(&response_body).unwrap();
    assert!(body.compacted, "compact should complete synchronously");

    let state = runtime
        .event_store()
        .session_read_model(&sid)
        .await
        .unwrap();
    let restored_context = astrcode_core::llm::LlmContent::join_text(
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

    let state_dto = get_json::<ConversationStateResponseDto>(
        app,
        &format!("/api/sessions/{session_id}/conversation/state"),
    )
    .await;
    assert_eq!(state_dto.session_id, session_id);
    assert_eq!(state_dto.cursor.value, state.cursor());
}

#[tokio::test]
async fn filesystem_directory_routes_list_create_and_validate_paths() {
    fn encode_query_value(raw: &str) -> String {
        let mut encoded = String::with_capacity(raw.len());
        for byte in raw.as_bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    encoded.push(char::from(*byte));
                },
                _ => {
                    use std::fmt::Write as _;
                    let _ = write!(encoded, "%{byte:02X}");
                },
            }
        }
        encoded
    }

    let runtime = runtime(Arc::new(ScriptedLlm::new(vec![]))).await;
    let app = router(runtime);

    let temp = tempfile::tempdir().unwrap();
    let root_path = temp.path().to_string_lossy().into_owned();
    let encoded_root = encode_query_value(&root_path);

    let initial: ListDirectoriesResponseDto = get_json(
        app.clone(),
        &format!("/api/fs/directories?path={encoded_root}"),
    )
    .await;
    assert!(initial.entries.is_empty());
    assert!(!initial.roots.is_empty());

    let created_resp = post_json_owned(
        app.clone(),
        "/api/fs/directories",
        serde_json::json!({
            "parentPath": initial.current_path,
            "name": "astrcode-demo"
        })
        .to_string(),
    )
    .await;
    assert_eq!(created_resp.status(), StatusCode::OK);
    let created: CreateDirectoryResponseDto =
        serde_json::from_slice(&body_bytes(created_resp).await).unwrap();
    assert_eq!(created.name, "astrcode-demo");
    assert!(temp.path().join("astrcode-demo").is_dir());

    let after: ListDirectoriesResponseDto = get_json(
        app.clone(),
        &format!("/api/fs/directories?path={encoded_root}"),
    )
    .await;
    assert_eq!(after.entries.len(), 1);
    assert_eq!(after.entries[0].name, "astrcode-demo");

    let invalid_resp = post_json_owned(
        app,
        "/api/fs/directories",
        serde_json::json!({
            "parentPath": after.current_path,
            "name": "../bad"
        })
        .to_string(),
    )
    .await;
    assert_eq!(invalid_resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn workbench_ui_kit_assets_and_extension_config_routes_work() {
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
            ..Default::default()
        })
        .await
        .expect("bootstrap_with should succeed"),
    );
    let app = router(Arc::clone(&runtime));

    let css_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/ui-kit/astrcode-ui.css")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(css_resp.status(), StatusCode::OK);
    assert!(
        css_resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("text/css")
    );

    let js_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/ui-kit/astrcode-bridge.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(js_resp.status(), StatusCode::OK);
    assert!(
        js_resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("application/javascript")
    );

    let cfg_resp: serde_json::Value =
        get_json(app.clone(), "/api/extensions/astrcode-channels/config").await;
    assert_eq!(cfg_resp["enabled"], false);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let webhook_port = listener.local_addr().unwrap().port();
    drop(listener);

    let enable_resp = post_json_owned(
        app.clone(),
        "/api/extensions/astrcode-channels/config",
        serde_json::json!({
            "enabled": true,
            "qqOfficial": {
                "enabled": true,
                "mode": "webhook",
                "appId": "102000888",
                "clientSecret": "workbench-test-secret",
                "listenHost": "127.0.0.1",
                "listenPort": webhook_port
            }
        })
        .to_string(),
    )
    .await;
    assert_eq!(enable_resp.status(), StatusCode::OK);

    let html_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/extensions/astrcode-channels/ui/index.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(html_resp.status(), StatusCode::OK);
    let csp = html_resp
        .headers()
        .get(axum::http::header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("connect-src 'none'"));
    assert!(csp.contains("/api/ui-kit/"));
    assert!(csp.contains("/api/extensions/astrcode-channels/ui/"));

    let app_js_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/extensions/astrcode-channels/ui/app.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(app_js_resp.status(), StatusCode::OK);

    let traversal_resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/extensions/astrcode-channels/ui/../secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        traversal_resp.status() == StatusCode::BAD_REQUEST
            || traversal_resp.status() == StatusCode::NOT_FOUND
    );

    shutdown_extensions_for_test(&runtime).await;
}

async fn create_session(app: Router) -> String {
    let response = post_json(app, "/api/sessions", r#"{"workingDir":"."}"#).await;
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice::<CreateSessionResponseDto>(&body_bytes(response).await)
        .unwrap()
        .session_id
}

async fn post_json(app: Router, uri: &str, body: &'static str) -> axum::response::Response {
    app.oneshot(
        Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn post_json_owned(app: Router, uri: &str, body: String) -> axum::response::Response {
    app.oneshot(
        Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn put_json_owned(app: Router, uri: &str, body: String) -> axum::response::Response {
    app.oneshot(
        Request::builder()
            .method(Method::PUT)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn get_json<T: serde::de::DeserializeOwned>(app: Router, uri: &str) -> T {
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&body_bytes(response).await).unwrap()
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

/// Thin wrapper around [`InMemoryEventStore`] that returns a temp directory
/// for `session_store_dir`, enabling extensions (like mode) that need a real
/// filesystem path for state persistence.
struct TestEventStore {
    inner: InMemoryEventStore,
    temp_dir: tempfile::TempDir,
}

impl TestEventStore {
    fn new() -> Self {
        Self {
            inner: InMemoryEventStore::new(),
            temp_dir: tempfile::tempdir().unwrap(),
        }
    }

    fn config_path(&self) -> PathBuf {
        self.temp_dir.path().join("config.toml")
    }
}

#[async_trait::async_trait]
impl EventReader for TestEventStore {
    async fn replay_events(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.inner.replay_events(session_id).await
    }

    async fn latest_cursor(&self, session_id: &SessionId) -> Result<Option<Cursor>, StorageError> {
        self.inner.latest_cursor(session_id).await
    }

    async fn replay_from(
        &self,
        session_id: &SessionId,
        cursor: &Cursor,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.inner.replay_from(session_id, cursor).await
    }

    async fn list_sessions(&self) -> Result<Vec<SessionId>, StorageError> {
        self.inner.list_sessions().await
    }
}

#[async_trait::async_trait]
impl SessionReader for TestEventStore {
    async fn session_read_model(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<SessionReadModel>, StorageError> {
        self.inner.session_read_model(session_id).await
    }

    async fn list_session_summaries(&self) -> Result<Vec<SessionSummary>, StorageError> {
        self.inner.list_session_summaries().await
    }
}

#[async_trait::async_trait]
impl ToolResultArtifactStore for TestEventStore {
    async fn read_tool_result_artifact(
        &self,
        session_id: &SessionId,
        artifact_id: &str,
        byte_offset: usize,
        max_bytes: usize,
    ) -> Result<ToolResultArtifactSlice, StorageError> {
        self.inner
            .read_tool_result_artifact(session_id, artifact_id, byte_offset, max_bytes)
            .await
    }

    async fn write_tool_result_artifact(
        &self,
        session_id: &SessionId,
        artifact: ToolResultArtifactInput,
    ) -> Result<ToolResultArtifactRef, StorageError> {
        self.inner
            .write_tool_result_artifact(session_id, artifact)
            .await
    }
}

#[async_trait::async_trait]
impl SessionPathResolver for TestEventStore {
    async fn session_store_dir(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<PathBuf>, StorageError> {
        // Verify the session exists, then return a subdirectory in temp.
        self.inner.session_read_model(session_id).await?;
        Ok(Some(self.temp_dir.path().join(session_id.as_str())))
    }

    async fn planned_session_store_dir(
        &self,
        session_id: &SessionId,
        _working_dir: &str,
        _parent_session_id: Option<&SessionId>,
        _source_extension: Option<&str>,
    ) -> Result<Option<PathBuf>, StorageError> {
        Ok(Some(self.temp_dir.path().join(session_id.as_str())))
    }
}

#[async_trait::async_trait]
impl SessionEventJournal for TestEventStore {
    async fn create_session(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
        self.inner.create_session(event).await
    }

    async fn append_event(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
        self.inner.append_event(event).await
    }

    async fn append_events(
        &self,
        events: Vec<DurableEvent>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.inner.append_events(events).await
    }
}

#[async_trait::async_trait]
impl astrcode_storage::SessionBlobStore for TestEventStore {
    async fn write_session_blob(
        &self,
        session_id: &SessionId,
        bytes: Vec<u8>,
    ) -> Result<astrcode_core::blob::SessionBlobRef, StorageError> {
        self.inner.write_session_blob(session_id, bytes).await
    }

    async fn read_session_blob(
        &self,
        session_id: &SessionId,
        blob_id: &str,
    ) -> Result<Vec<u8>, StorageError> {
        self.inner.read_session_blob(session_id, blob_id).await
    }
}

#[async_trait::async_trait]
impl SessionStore for TestEventStore {
    async fn event_consumer_state(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
    ) -> Result<astrcode_storage::EventConsumerState, StorageError> {
        self.inner
            .event_consumer_state(session_id, consumer_id)
            .await
    }

    async fn checkpoint_event_consumer(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
        expected_revision: u64,
        seq: u64,
    ) -> Result<astrcode_storage::EventConsumerCheckpointOutcome, StorageError> {
        self.inner
            .checkpoint_event_consumer(session_id, consumer_id, expected_revision, seq)
            .await
    }

    async fn record_event_consumer_failure(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
        expected_revision: u64,
        seq: u64,
        error: &str,
        quarantine_after: u32,
    ) -> Result<astrcode_storage::EventConsumerFailureOutcome, StorageError> {
        self.inner
            .record_event_consumer_failure(
                session_id,
                consumer_id,
                expected_revision,
                seq,
                error,
                quarantine_after,
            )
            .await
    }

    async fn set_event_consumer_paused(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
        paused: bool,
    ) -> Result<astrcode_storage::EventConsumerState, StorageError> {
        self.inner
            .set_event_consumer_paused(session_id, consumer_id, paused)
            .await
    }

    async fn reset_event_consumer_checkpoint(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
        reset: astrcode_storage::EventConsumerCheckpointReset,
    ) -> Result<astrcode_storage::EventConsumerState, StorageError> {
        self.inner
            .reset_event_consumer_checkpoint(session_id, consumer_id, reset)
            .await
    }
    async fn delete_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
        self.inner.delete_session(session_id).await
    }
}

async fn runtime(llm_provider: Arc<dyn LlmProvider>) -> Arc<ServerRuntime> {
    runtime_with_extensions(llm_provider, Vec::new()).await
}

async fn runtime_with_extensions(
    llm_provider: Arc<dyn LlmProvider>,
    extensions: Vec<Arc<dyn Extension>>,
) -> Arc<ServerRuntime> {
    let event_store = Arc::new(TestEventStore::new());
    let config_path = event_store.config_path();
    runtime_with_event_store(llm_provider, event_store, config_path, extensions).await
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
        permissions: Default::default(),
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
        std::path::PathBuf::from("."),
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

async fn spawn_http_server_for_ws(
    server_app: Arc<ServerApp>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = app_router(Arc::clone(&server_app));
    let shutdown_token = server_app.runtime().shutdown_token().clone();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                shutdown_token.cancelled().await;
            })
            .await;
    });
    (addr, handle)
}

async fn send_ws_jsonrpc(ws: &mut TestWsStream, payload: serde_json::Value) {
    use futures_util::SinkExt as _;
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        payload.to_string().into(),
    ))
    .await
    .unwrap();
}

async fn recv_ws_json(ws: &mut TestWsStream) -> serde_json::Value {
    use futures_util::StreamExt as _;
    let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for ACP WebSocket message")
        .expect("ACP WebSocket stream ended unexpectedly")
        .expect("ACP WebSocket read error");
    let text = frame.into_text().expect("expected UTF-8 text frame");
    serde_json::from_str(&text).expect("valid JSON-RPC frame")
}

async fn recv_ws_until_id(
    ws: &mut TestWsStream,
    id: i64,
) -> (serde_json::Value, Vec<serde_json::Value>) {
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
) -> (serde_json::Value, Vec<serde_json::Value>) {
    send_ws_jsonrpc(
        ws,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }),
    )
    .await;
    recv_ws_until_id(ws, id).await
}

#[tokio::test]
async fn acp_websocket_runs_full_turn_and_shares_sessions_with_http_server() {
    use agent_client_protocol::{
        schema::ProtocolVersion,
        v1::schema::{
            ContentBlock, InitializeRequest, InitializeResponse, NewSessionRequest,
            NewSessionResponse, PromptRequest, PromptResponse, SessionNotification, SessionUpdate,
            StopReason, TextContent,
        },
    };

    let runtime = runtime(Arc::new(immediate_llm())).await;
    let server_app = ServerApp::new(Arc::clone(&runtime));
    let (addr, server_handle) = spawn_http_server_for_ws(Arc::clone(&server_app)).await;
    let ws_url = format!("ws://{addr}/api/acp");

    let (mut ws, _response) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();

    // 1. Initialize over WebSocket
    let (init_msg, _) = call_ws_jsonrpc(
        &mut ws,
        1,
        "initialize",
        InitializeRequest::new(ProtocolVersion::V1),
    )
    .await;
    let init: InitializeResponse = serde_json::from_value(init_msg["result"].clone()).unwrap();
    assert_eq!(init.protocol_version, ProtocolVersion::V1);
    assert_eq!(init.agent_info.as_ref().unwrap().name, "astrcode");

    // 2. Create a session via ACP and confirm the HTTP API sees the exact same session
    let (created_msg, _) = call_ws_jsonrpc(
        &mut ws,
        2,
        "session/new",
        NewSessionRequest::new(std::env::temp_dir()),
    )
    .await;
    let created: NewSessionResponse =
        serde_json::from_value(created_msg["result"].clone()).unwrap();
    let acp_session_id = created.session_id.to_string();

    let sessions_resp = app_router(Arc::clone(&server_app))
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sessions_resp.status(), StatusCode::OK);
    let listed: SessionListResponseDto =
        serde_json::from_slice(&body_bytes(sessions_resp).await).unwrap();
    assert!(
        listed
            .sessions
            .iter()
            .any(|s| s.session_id == acp_session_id),
        "ACP session {acp_session_id} should be visible on the shared HTTP server"
    );

    // 3. Submit a prompt and receive streaming session/update notifications + PromptResponse
    let (prompt_msg, notifs) = call_ws_jsonrpc(
        &mut ws,
        3,
        "session/prompt",
        PromptRequest::new(
            created.session_id.clone(),
            vec![ContentBlock::Text(TextContent::new("hello over ws"))],
        ),
    )
    .await;
    let prompt_response: PromptResponse =
        serde_json::from_value(prompt_msg["result"].clone()).unwrap();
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
        !server_app.runtime().shutdown_token().is_cancelled(),
        "disconnecting an ACP WebSocket client must not shut down the server"
    );
    let (mut ws2, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let (init2, _) = call_ws_jsonrpc(
        &mut ws2,
        10,
        "initialize",
        InitializeRequest::new(ProtocolVersion::V1),
    )
    .await;
    assert!(init2.get("result").is_some());

    server_app.shutdown().await;
    let _ = server_handle.await;
}

#[tokio::test]
async fn acp_websocket_enforces_origin_allowlist() {
    use agent_client_protocol::{schema::ProtocolVersion, v1::schema::InitializeRequest};
    use tokio_tungstenite::tungstenite::{ClientRequestBuilder, Error as WsError, http::Uri};

    let runtime = runtime(Arc::new(immediate_llm())).await;
    let server_app = ServerApp::new(Arc::clone(&runtime));
    let (addr, server_handle) = spawn_http_server_for_ws(Arc::clone(&server_app)).await;
    let uri: Uri = format!("ws://{addr}/api/acp").parse().unwrap();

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

    server_app.shutdown().await;
    let _ = server_handle.await;
}

#[tokio::test]
async fn acp_websocket_rejects_binary_frames_and_closes_on_server_shutdown() {
    use agent_client_protocol::{schema::ProtocolVersion, v1::schema::InitializeRequest};
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

    let runtime = runtime(Arc::new(immediate_llm())).await;
    let server_app = ServerApp::new(Arc::clone(&runtime));
    let (addr, server_handle) = spawn_http_server_for_ws(Arc::clone(&server_app)).await;
    let ws_url = format!("ws://{addr}/api/acp");

    // Binary frame terminates that connection cleanly without affecting the server
    let (mut bad_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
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
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let _ = call_ws_jsonrpc(
        &mut ws,
        1,
        "initialize",
        InitializeRequest::new(ProtocolVersion::V1),
    )
    .await;

    server_app.shutdown().await;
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
    let _ = server_handle.await;
}

#[tokio::test]
async fn acp_websocket_supports_capabilities_list_load_resume_mode_and_delete() {
    use agent_client_protocol::{
        schema::ProtocolVersion,
        v1::schema::{
            CloseSessionRequest, ContentBlock, DeleteSessionRequest, EmbeddedResource,
            EmbeddedResourceResource, InitializeRequest, InitializeResponse, ListSessionsRequest,
            ListSessionsResponse, LoadSessionRequest, NewSessionRequest, NewSessionResponse,
            PromptRequest, PromptResponse, ResumeSessionRequest, SessionNotification,
            SessionUpdate, SetSessionConfigOptionRequest, SetSessionModeRequest, StopReason,
            TextContent, TextResourceContents,
        },
    };

    let runtime = runtime(Arc::new(immediate_llm())).await;
    let server_app = ServerApp::new(Arc::clone(&runtime));
    let (addr, server_handle) = spawn_http_server_for_ws(Arc::clone(&server_app)).await;
    let ws_url = format!("ws://{addr}/api/acp");

    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();

    // 1. Initialize advertises rich stable ACP v1 capabilities
    let (init_msg, _) = call_ws_jsonrpc(
        &mut ws,
        1,
        "initialize",
        InitializeRequest::new(ProtocolVersion::V1),
    )
    .await;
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
    let (created_msg, _) = call_ws_jsonrpc(
        &mut ws,
        2,
        "session/new",
        NewSessionRequest::new(cwd.clone()),
    )
    .await;
    let created: NewSessionResponse =
        serde_json::from_value(created_msg["result"].clone()).unwrap();
    let modes = created
        .modes
        .expect("bundled mode extension should expose modes");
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
    let (prompt_msg, prompt_notifs) = call_ws_jsonrpc(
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
    let prompt_resp: PromptResponse = serde_json::from_value(prompt_msg["result"].clone()).unwrap();
    assert_eq!(prompt_resp.stop_reason, StopReason::EndTurn);
    assert!(prompt_notifs.iter().any(|n| {
        n.get("method").and_then(|v| v.as_str()) == Some("session/update")
            && n["params"]["update"]["sessionUpdate"] == "session_info_update"
            && n["params"]["update"]["title"] == "summarize note"
    }));

    // Second turn must not overwrite the session's initial title
    let (second_prompt_msg, second_notifs) = call_ws_jsonrpc(
        &mut ws,
        31,
        "session/prompt",
        PromptRequest::new(
            created.session_id.clone(),
            vec![ContentBlock::Text(TextContent::new("follow-up question"))],
        ),
    )
    .await;
    let second_resp: PromptResponse =
        serde_json::from_value(second_prompt_msg["result"].clone()).unwrap();
    assert_eq!(second_resp.stop_reason, StopReason::EndTurn);
    assert!(second_notifs.iter().any(|n| {
        n["params"]["update"]["sessionUpdate"] == "session_info_update"
            && n["params"]["update"].get("title").is_none()
            && n["params"]["update"].get("updatedAt").is_some()
    }));

    // 4. session/list returns the session filtered by cwd
    let (list_msg, _) = call_ws_jsonrpc(
        &mut ws,
        4,
        "session/list",
        ListSessionsRequest::new().cwd(cwd.clone()),
    )
    .await;
    let listed: ListSessionsResponse = serde_json::from_value(list_msg["result"].clone()).unwrap();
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
    let (mode_prompt_msg, mode_notifs) = call_ws_jsonrpc(
        &mut ws,
        60,
        "session/prompt",
        PromptRequest::new(
            created.session_id.clone(),
            vec![ContentBlock::Text(TextContent::new("/mode code"))],
        ),
    )
    .await;
    let mode_resp: PromptResponse =
        serde_json::from_value(mode_prompt_msg["result"].clone()).unwrap();
    assert_eq!(mode_resp.stop_reason, StopReason::EndTurn);
    assert!(
        !mode_notifs
            .iter()
            .any(|n| n["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
    );

    let (cmd_prompt_msg, cmd_notifs) = call_ws_jsonrpc(
        &mut ws,
        61,
        "session/prompt",
        PromptRequest::new(
            created.session_id.clone(),
            vec![ContentBlock::Text(TextContent::new("/goal"))],
        ),
    )
    .await;
    let cmd_resp: PromptResponse =
        serde_json::from_value(cmd_prompt_msg["result"].clone()).unwrap();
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
    let (mut ws2, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let _ = call_ws_jsonrpc(
        &mut ws2,
        1,
        "initialize",
        InitializeRequest::new(ProtocolVersion::V1),
    )
    .await;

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

    let (list_after_msg, _) =
        call_ws_jsonrpc(&mut ws2, 6, "session/list", ListSessionsRequest::new()).await;
    let list_after: ListSessionsResponse =
        serde_json::from_value(list_after_msg["result"].clone()).unwrap();
    assert!(
        !list_after
            .sessions
            .iter()
            .any(|s| s.session_id == created.session_id)
    );

    server_app.shutdown().await;
    let _ = server_handle.await;
}

#[tokio::test]
async fn acp_websocket_cancels_in_flight_prompt_without_blocking_dispatch_loop() {
    use agent_client_protocol::{
        schema::ProtocolVersion,
        v1::schema::{
            CancelNotification, ContentBlock, InitializeRequest, NewSessionRequest,
            NewSessionResponse, PromptRequest, PromptResponse, StopReason, TextContent,
        },
    };

    let runtime = runtime(Arc::new(PendingLlm)).await;
    let server_app = ServerApp::new(Arc::clone(&runtime));
    let (addr, server_handle) = spawn_http_server_for_ws(Arc::clone(&server_app)).await;
    let ws_url = format!("ws://{addr}/api/acp");

    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let _ = call_ws_jsonrpc(
        &mut ws,
        1,
        "initialize",
        InitializeRequest::new(ProtocolVersion::V1),
    )
    .await;

    let (created_msg, _) = call_ws_jsonrpc(
        &mut ws,
        2,
        "session/new",
        NewSessionRequest::new(std::env::temp_dir()),
    )
    .await;
    let created: NewSessionResponse =
        serde_json::from_value(created_msg["result"].clone()).unwrap();

    // Start an in-flight prompt backed by PendingLlm, then cancel on the SAME connection
    send_ws_jsonrpc(
        &mut ws,
        serde_json::json!({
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
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": CancelNotification::new(created.session_id.clone()),
        }),
    )
    .await;

    let (prompt_msg, _) = recv_ws_until_id(&mut ws, 3).await;
    let prompt_resp: PromptResponse = serde_json::from_value(prompt_msg["result"].clone()).unwrap();
    assert_eq!(prompt_resp.stop_reason, StopReason::Cancelled);

    server_app.shutdown().await;
    let _ = server_handle.await;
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
        let _ = std::process::Command::new("git")
            .args(["config", "user.email", "test@astrcode.local"])
            .current_dir(root)
            .status();
        let _ = std::process::Command::new("git")
            .args(["config", "user.name", "AstrCode Test"])
            .current_dir(root)
            .status();
        let _ = std::process::Command::new("git")
            .args(["add", "src/lib.rs"])
            .current_dir(root)
            .status();
        let _ = std::process::Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(root)
            .status();
    }

    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let created = post_json_owned(
        app.clone(),
        "/api/sessions",
        serde_json::json!({ "workingDir": root.to_string_lossy() }).to_string(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::OK);
    let session_id = serde_json::from_slice::<CreateSessionResponseDto>(&body_bytes(created).await)
        .unwrap()
        .session_id;

    // 1. Tree listing excludes sensitive files such as `.env`.
    let tree_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_id}/workspace/tree?depth=2"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tree_res.status(), StatusCode::OK);
    let tree: WorkspaceTreeResponseDto =
        serde_json::from_slice(&body_bytes(tree_res).await).unwrap();
    assert!(tree.entries.iter().any(|entry| entry.path == "src"));
    assert!(!tree.entries.iter().any(|entry| entry.name == ".env"));

    // 2. Direct read of `.env` and path traversal are rejected.
    let env_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/sessions/{session_id}/workspace/file?path=.env"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(env_res.status(), StatusCode::FORBIDDEN);

    let traversal_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/sessions/{session_id}/workspace/file?path=../secret.txt"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(traversal_res.status(), StatusCode::FORBIDDEN);

    let empty_path_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_id}/workspace/file?path="))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_path_res.status(), StatusCode::BAD_REQUEST);

    // 3. Search finds `src/lib.rs` and never leaks `.env`.
    let search_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_id}/workspace/search?q=lib"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(search_res.status(), StatusCode::OK);
    let search: WorkspaceSearchResponseDto =
        serde_json::from_slice(&body_bytes(search_res).await).unwrap();
    assert!(search.items.iter().any(|item| item.path == "src/lib.rs"));
    assert!(!search.items.iter().any(|item| item.path == ".env"));

    // 3b. Empty search query returns workspace files without leaking `.env`.
    let empty_search_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/sessions/{session_id}/workspace/search?q="))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_search_res.status(), StatusCode::OK);
    let empty_search: WorkspaceSearchResponseDto =
        serde_json::from_slice(&body_bytes(empty_search_res).await).unwrap();
    assert!(
        empty_search
            .items
            .iter()
            .any(|item| item.path == "src/lib.rs")
    );
    assert!(!empty_search.items.iter().any(|item| item.path == ".env"));

    // 3c. Files larger than 2 MiB are returned truncated with bounded payload.
    let huge_content = "x".repeat(2 * 1024 * 1024 + 512);
    fs::write(root.join("huge.txt"), &huge_content).unwrap();
    let huge_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/sessions/{session_id}/workspace/file?path=huge.txt"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(huge_res.status(), StatusCode::OK);
    let huge_body = to_bytes(huge_res.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    let huge_file: WorkspaceFileResponseDto = serde_json::from_slice(&huge_body).unwrap();
    assert!(huge_file.truncated);
    assert_eq!(huge_file.content.len(), 2 * 1024 * 1024);
    assert_eq!(huge_file.bytes, huge_content.len() as u64);
    assert!(huge_file.etag.is_empty());
    fs::remove_file(root.join("huge.txt")).unwrap();

    // 4. Read `src/lib.rs`, verify stale-etag conflict returns 409 with currentEtag, then save with
    //    valid etag.
    let read_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/sessions/{session_id}/workspace/file?path=src/lib.rs"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_res.status(), StatusCode::OK);
    let initial_file: WorkspaceFileResponseDto =
        serde_json::from_slice(&body_bytes(read_res).await).unwrap();
    assert_eq!(initial_file.total_lines, 3);

    let conflict_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(format!("/api/sessions/{session_id}/workspace/file"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "path": "src/lib.rs",
                        "content": "pub fn answer() -> u32 {\n    42\n}\n",
                        "expectedEtag": "stale-etag"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(conflict_res.status(), StatusCode::CONFLICT);
    let conflict_json: serde_json::Value =
        serde_json::from_slice(&body_bytes(conflict_res).await).unwrap();
    assert_eq!(conflict_json["code"], "workspace_etag_conflict");
    assert_eq!(conflict_json["currentEtag"], initial_file.etag);

    let save_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(format!("/api/sessions/{session_id}/workspace/file"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "path": "src/lib.rs",
                        "content": "pub fn answer() -> u32 {\n    42\n}\n",
                        "expectedEtag": initial_file.etag
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(save_res.status(), StatusCode::OK);
    let saved: WriteWorkspaceFileResponseDto =
        serde_json::from_slice(&body_bytes(save_res).await).unwrap();
    assert_ne!(saved.etag, initial_file.etag);

    // 5. Verify `/changes` and `/diff` reflect the edit when git is available.
    if git_ok {
        let changes_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/api/sessions/{session_id}/workspace/changes"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(changes_res.status(), StatusCode::OK);
        let changes: WorkspaceChangesResponseDto =
            serde_json::from_slice(&body_bytes(changes_res).await).unwrap();
        assert!(changes.files.iter().any(|f| f.path == "src/lib.rs"));

        let diff_res = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!(
                        "/api/sessions/{session_id}/workspace/diff?path=src/lib.rs"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(diff_res.status(), StatusCode::OK);
        let diff: WorkspaceFileDiffResponseDto =
            serde_json::from_slice(&body_bytes(diff_res).await).unwrap();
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
                serde_json::json!({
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

    let runtime = runtime_with_extensions(
        Arc::new(immediate_llm()),
        vec![Arc::new(SessionProbeExtension)],
    )
    .await;
    let app = router(Arc::clone(&runtime));
    let temp = tempfile::tempdir().unwrap();
    let created = post_json_owned(
        app.clone(),
        "/api/sessions",
        serde_json::json!({ "workingDir": temp.path().to_string_lossy() }).to_string(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::OK);
    let session_id = serde_json::from_slice::<CreateSessionResponseDto>(&body_bytes(created).await)
        .unwrap()
        .session_id;

    // 1. Valid sessionId query binds session context onto HttpContext.
    let bound = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/extensions/session-probe-http/probe?sessionId={session_id}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bound.status(), StatusCode::OK);
    let bound_body: serde_json::Value = serde_json::from_slice(&body_bytes(bound).await).unwrap();
    assert_eq!(bound_body["hasSessionScope"], true);

    // 2. Unknown sessionId is rejected with 404 before invoking the extension handler.
    let missing = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/extensions/session-probe-http/probe?sessionId=does-not-exist")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // 3. Omitting sessionId continues to invoke the handler unscoped.
    let unscoped = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/extensions/session-probe-http/probe")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unscoped.status(), StatusCode::OK);
    let unscoped_body: serde_json::Value =
        serde_json::from_slice(&body_bytes(unscoped).await).unwrap();
    assert_eq!(unscoped_body["hasSessionScope"], false);
}

#[tokio::test]
async fn mutating_http_routes_block_cross_origin_requests_and_allow_loopback_or_tauri() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));

    let blocked = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/config/reload")
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    let err: ConversationErrorEnvelopeDto =
        serde_json::from_slice(&body_bytes(blocked).await).unwrap();
    assert_eq!(err.code, "origin_not_allowed");

    let null_origin = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/config/reload")
                .header(header::ORIGIN, "null")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(null_origin.status(), StatusCode::FORBIDDEN);

    for allowed_origin in [
        "http://127.0.0.1:3847",
        "http://localhost:5173",
        "http://[::1]:3847",
        "tauri://localhost",
    ] {
        let allowed = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/sessions")
                    .header(header::ORIGIN, allowed_origin)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"workingDir":"."}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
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
    let runtime = runtime(failing_llm).await;
    let app = router(Arc::clone(&runtime));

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

    let invalid_json = post_json(app.clone(), "/api/models/test", "{").await;
    assert_eq!(invalid_json.status(), StatusCode::BAD_REQUEST);

    let half_specified = post_json(
        app.clone(),
        "/api/models/test",
        r#"{"profileName":"only-profile"}"#,
    )
    .await;
    assert_eq!(half_specified.status(), StatusCode::BAD_REQUEST);

    let failed = post_json(app.clone(), "/api/models/test", "{}").await;
    assert_eq!(failed.status(), StatusCode::OK);
    let body: astrcode_protocol::http::ModelTestResponseDto =
        serde_json::from_slice(&body_bytes(failed).await).unwrap();
    assert!(!body.success, "LlmEvent::Failed must not report success");
    assert!(
        body.message.contains("invalid credentials"),
        "unexpected error message: {}",
        body.message
    );
}

#[tokio::test]
async fn workbench_and_ui_kit_do_not_reflect_forwarded_host_or_set_wildcard_cors() {
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));

    let html_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/extensions/astrcode-coding/ui/index.html")
                .header("x-forwarded-host", "attacker.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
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

    let ui_kit_resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/ui-kit/astrcode-bridge.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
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
    let runtime = runtime(Arc::new(immediate_llm())).await;
    let app = router(Arc::clone(&runtime));
    let session_id = create_session(app.clone()).await;

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/sessions/{session_id}/conversation/items?before=timeline-v1:e:\
                     8000000000000000"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}
