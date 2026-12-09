//! 扩展查看 / 重载 / 启停路由。

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use astrcode_core::types::SessionId;
use astrcode_extension_sdk::extension::{
    Extension, ExtensionConfigUpdate, ExtensionError, ExtensionHttpAccess, ExtensionHttpMethod,
    ExtensionHttpRequest, validate_workbench_asset,
};
use astrcode_extensions::runner::{
    ExtensionHttpDispatchResult, ExtensionHttpSessionScope, ExtensionStageDiagnostics,
    ExtensionStageStatus,
};
use astrcode_protocol::{
    http::{
        ExtensionDeclarationDto, ExtensionDiagnosticsDto, ExtensionHttpRouteDto,
        ExtensionListResponseDto, ExtensionReloadResponseDto, ExtensionStageDiagnosticsDto,
        ExtensionStateDto, SetExtensionEnabledRequest, SetExtensionEnabledResponseDto,
    },
    wire::{ExtensionSourceDto, ExtensionStageStatusDto},
};
use axum::{
    Json,
    body::{Body, Bytes},
    extract::{OriginalUri, Path, Query, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use super::{
    super::{
        HttpState, bad_request_response, error_response, internal_error_response,
        not_found_response,
    },
    config_update_error_response, reload_extension_registry, update_config,
};
use crate::protocol_mapping::{
    custom_event_declaration_to_dto, custom_event_subscription_to_dto, extension_capability_to_dto,
    extension_http_method_to_dto, keybinding_to_dto, slash_command_to_dto, status_item_to_dto,
    transport_feature_to_dto, workbench_view_to_dto,
};

fn build_workbench_csp(extension_id: &str, headers: &HeaderMap) -> String {
    let mut origins = vec![
        "http://127.0.0.1:*".to_owned(),
        "http://localhost:*".to_owned(),
        "http://[::1]:*".to_owned(),
    ];

    for header_name in [
        header::HeaderName::from_static("x-forwarded-host"),
        header::HOST,
    ] {
        let Some(raw) = headers.get(&header_name).and_then(|v| v.to_str().ok()) else {
            continue;
        };
        let host = raw.split(',').next().unwrap_or("").trim();
        let is_valid_host = !host.is_empty()
            && host.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-' | b'[' | b']')
            });
        if !is_valid_host {
            continue;
        }
        let lower = host.to_ascii_lowercase();
        if lower.starts_with("127.0.0.1")
            || lower.starts_with("localhost")
            || lower.starts_with("[::1]")
        {
            continue;
        }
        for scheme in ["http", "https"] {
            let origin = format!("{scheme}://{host}");
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
    }

    let safe_extension_id = !extension_id.is_empty()
        && extension_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));

    let mut script_style_sources = Vec::with_capacity(origins.len() * 2);
    for origin in &origins {
        script_style_sources.push(format!("{origin}/api/ui-kit/"));
        if safe_extension_id {
            script_style_sources.push(format!("{origin}/api/extensions/{extension_id}/ui/"));
        }
    }

    let origins_joined = origins.join(" ");
    let sources_joined = script_style_sources.join(" ");
    format!(
        "default-src 'none'; script-src 'self' {sources_joined}; style-src 'self' 'unsafe-inline' \
         {sources_joined}; img-src 'self' data: {origins_joined}; font-src 'self' data: \
         {origins_joined}; connect-src 'none'; form-action 'none'; base-uri 'none'; object-src \
         'none'"
    )
}

pub(in crate::http) async fn list_extensions(State(state): State<HttpState>) -> Response {
    Json(ExtensionListResponseDto {
        extensions: collect_extensions(&state).await,
    })
    .into_response()
}

pub(in crate::http) async fn reload_extensions(State(state): State<HttpState>) -> Response {
    let reload_errors = reload_extension_registry(&state).await;
    Json(ExtensionReloadResponseDto { reload_errors }).into_response()
}

pub(in crate::http) async fn set_enabled(
    State(state): State<HttpState>,
    Json(request): Json<SetExtensionEnabledRequest>,
) -> Response {
    let update_result = update_config(&state, |candidate| {
        candidate
            .runtime
            .extension_states
            .get_or_insert_with(BTreeMap::new)
            .insert(request.extension_id, request.enabled);
        Ok(())
    })
    .await;
    if let Err(error) = update_result {
        return error.into_response();
    }

    Json(SetExtensionEnabledResponseDto {
        success: true,
        reload_errors: Vec::new(),
    })
    .into_response()
}

pub(in crate::http) async fn dispatch_public_http(
    State(state): State<HttpState>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    let Some(method) = extension_http_method(&method) else {
        return not_found_response("route_not_found", "route not found");
    };
    let request = ExtensionHttpRequest {
        method,
        path: uri.path().to_owned(),
        path_params: BTreeMap::new(),
        query: uri.query().map(str::to_owned),
        body: serde_json::Value::Null,
    };
    let result = state
        .app
        .runtime()
        .extension_runner()
        .dispatch_public_http_route(request, &body)
        .await;
    extension_http_response(result)
}

#[derive(Debug, Default, Deserialize)]
pub(in crate::http) struct OptionalExtensionSessionQuery {
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
}

pub(in crate::http) async fn dispatch_authenticated_http(
    State(state): State<HttpState>,
    Path((extension_id, path)): Path<(String, String)>,
    Query(session_query): Query<OptionalExtensionSessionQuery>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    let Some(method) = extension_http_method(&method) else {
        return not_found_response("route_not_found", "route not found");
    };
    let session_scope = match session_query
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(raw_session_id) => {
            let session_id = SessionId::from(raw_session_id.to_owned());
            let read_model = match state
                .app
                .runtime()
                .session_manager()
                .read_model(&session_id)
                .await
            {
                Ok(model) => model,
                Err(error) if error.is_not_found() => {
                    return not_found_response("session_not_found", "session not found");
                },
                Err(error) => {
                    return internal_error_response("session_lookup_failed", error);
                },
            };
            let session_store_dir = match state
                .app
                .runtime()
                .event_store()
                .session_store_dir(&session_id)
                .await
            {
                Ok(dir) => dir,
                Err(error) => {
                    return internal_error_response("session_store_dir_failed", error);
                },
            };
            Some(ExtensionHttpSessionScope {
                session_id,
                working_dir: PathBuf::from(&read_model.identity.working_dir),
                session_store_dir,
            })
        },
        None => None,
    };
    let request = ExtensionHttpRequest {
        method,
        path: format!("/{path}"),
        path_params: BTreeMap::new(),
        query: uri.query().map(str::to_owned),
        body: serde_json::Value::Null,
    };
    let result = state
        .app
        .runtime()
        .extension_runner()
        .dispatch_authenticated_http_route_with_session(
            &extension_id,
            session_scope,
            request,
            &body,
        )
        .await;
    extension_http_response(result)
}

fn extension_http_response(
    result: Result<ExtensionHttpDispatchResult, astrcode_extension_sdk::extension::ExtensionError>,
) -> Response {
    match result {
        Ok(ExtensionHttpDispatchResult::Response(response)) => {
            match StatusCode::from_u16(response.status) {
                Ok(status) => (status, Json(response.body)).into_response(),
                Err(error) => internal_error_response("invalid_extension_status", error),
            }
        },
        Ok(ExtensionHttpDispatchResult::NotFound) => not_found_response(
            "extension_route_not_found",
            "extension HTTP route not found",
        ),
        Ok(ExtensionHttpDispatchResult::MethodNotAllowed) => error_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "extension_http_method_not_allowed",
            "extension HTTP route does not support this method",
        ),
        Ok(ExtensionHttpDispatchResult::PayloadTooLarge { max_body_bytes }) => error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "extension_http_body_too_large",
            format!("extension HTTP body exceeds {max_body_bytes} bytes"),
        ),
        Ok(ExtensionHttpDispatchResult::InvalidJson { message }) => {
            bad_request_response("invalid_extension_http_json", message)
        },
        Err(error) => internal_error_response("extension_http_failed", error),
    }
}

pub(in crate::http) async fn serve_workbench_asset(
    State(state): State<HttpState>,
    headers: HeaderMap,
    Path((extension_id, asset_path)): Path<(String, String)>,
) -> Response {
    let trimmed = asset_path.trim();
    let normalized_path = if trimmed.starts_with('/') {
        trimmed.to_owned()
    } else {
        format!("/{trimmed}")
    };
    let probe = astrcode_extension_sdk::extension::WorkbenchAsset {
        path: normalized_path.clone(),
        content_type: "application/octet-stream".into(),
        bytes: Vec::new(),
    };
    if let Err(reason) = validate_workbench_asset(&probe) {
        return bad_request_response("invalid_asset_path", reason);
    }

    let Some(asset) = state
        .app
        .runtime()
        .extension_runner()
        .workbench_asset(&extension_id, &normalized_path)
        .await
    else {
        return not_found_response("workbench_asset_not_found", "workbench asset not found");
    };

    let Ok(content_type) = HeaderValue::from_str(&asset.content_type) else {
        return internal_error_response("invalid_asset_content_type", "invalid asset MIME type");
    };
    let csp = build_workbench_csp(&extension_id, &headers);
    let Ok(csp_header) = HeaderValue::from_str(&csp) else {
        return internal_error_response("invalid_workbench_csp", "invalid workbench CSP header");
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CONTENT_SECURITY_POLICY, csp_header)
        .body(Body::from(asset.bytes))
        .unwrap_or_else(|error| internal_error_response("workbench_asset_failed", error))
}

pub(in crate::http) async fn get_extension_config(
    State(state): State<HttpState>,
    Path(extension_id): Path<String>,
) -> Response {
    Json(load_extension_config_view(&state, &extension_id).await).into_response()
}

pub(in crate::http) async fn update_extension_config(
    State(state): State<HttpState>,
    Path(extension_id): Path<String>,
    body: Bytes,
) -> Response {
    let payload = match serde_json::from_slice::<serde_json::Value>(&body) {
        Ok(val) if val.is_object() => val,
        Ok(_) => {
            return bad_request_response(
                "invalid_input",
                "extension config payload must be a JSON object",
            );
        },
        Err(error) => {
            return bad_request_response("invalid_input", error.to_string());
        },
    };

    let loaded = state
        .app
        .runtime()
        .extension_runner()
        .loaded_extension(&extension_id)
        .await;

    let target_id = extension_id.clone();
    let custom_update = match state
        .app
        .runtime()
        .config_manager()
        .update_and_save_async(move |mut candidate| async move {
            let empty_states = BTreeMap::new();
            let states = candidate
                .runtime
                .extension_states
                .as_ref()
                .unwrap_or(&empty_states);
            let currently_enabled =
                astrcode_bundled_extensions::extension_enabled(states, &target_id);
            let mut entry_value = candidate
                .extensions
                .as_ref()
                .and_then(|map| map.get(&target_id))
                .cloned()
                .unwrap_or(serde_json::Value::Null);

            match resolve_extension_config_update(
                loaded.as_deref(),
                &target_id,
                &mut entry_value,
                &payload,
                currently_enabled,
            )
            .await
            {
                Some(Ok(update)) => {
                    if let Some(enabled) = update.enabled {
                        candidate
                            .runtime
                            .extension_states
                            .get_or_insert_with(BTreeMap::new)
                            .insert(target_id.clone(), enabled);
                    }
                    if entry_value.is_null() {
                        if let Some(extensions) = candidate.extensions.as_mut() {
                            extensions.remove(&target_id);
                        }
                    } else {
                        candidate
                            .extensions
                            .get_or_insert_with(Default::default)
                            .insert(target_id, entry_value);
                    }
                    Ok((candidate, Some(update)))
                },
                Some(Err(error)) => Err(error),
                None => {
                    candidate
                        .extensions
                        .get_or_insert_with(Default::default)
                        .insert(target_id, payload);
                    Ok((candidate, None))
                },
            }
        })
        .await
    {
        Ok(update) => update,
        Err(error) => {
            return config_update_error_response(
                error,
                "save_failed",
                extension_config_mutation_error_response,
            );
        },
    };

    let Some(update) = custom_update else {
        return Json(serde_json::json!({ "success": true })).into_response();
    };

    let view = load_extension_config_view(&state, &extension_id).await;

    let mut response = serde_json::json!({
        "success": true,
        "config": view,
    });
    if let Some(warning) = update.warning {
        response["warning"] = serde_json::Value::String(warning);
    }
    Json(response).into_response()
}

async fn load_extension_config_view(state: &HttpState, extension_id: &str) -> serde_json::Value {
    let loaded = state
        .app
        .runtime()
        .extension_runner()
        .loaded_extension(extension_id)
        .await;
    let (raw, effective) = state.app.runtime().config_manager().config_snapshot().await;
    let enabled = astrcode_bundled_extensions::extension_enabled(
        &effective.extensions.extension_states,
        extension_id,
    );
    let raw_config = raw
        .extensions
        .as_ref()
        .and_then(|map| map.get(extension_id))
        .cloned()
        .unwrap_or_else(|| serde_json::Value::Object(Default::default()));

    resolve_extension_config_view(loaded.as_deref(), extension_id, &raw_config, enabled)
        .await
        .unwrap_or_else(|| default_extension_config_view(extension_id, enabled, raw_config))
}

async fn resolve_extension_config_view(
    loaded: Option<&dyn Extension>,
    extension_id: &str,
    raw: &serde_json::Value,
    enabled: bool,
) -> Option<serde_json::Value> {
    match loaded {
        Some(extension) => extension.config_view(raw, enabled).await,
        None => {
            astrcode_bundled_extensions::bundled_extension_config_view(extension_id, raw, enabled)
                .await
        },
    }
}

async fn resolve_extension_config_update(
    loaded: Option<&dyn Extension>,
    extension_id: &str,
    current: &mut serde_json::Value,
    patch: &serde_json::Value,
    currently_enabled: bool,
) -> Option<Result<ExtensionConfigUpdate, ExtensionError>> {
    match loaded {
        Some(extension) => {
            extension
                .apply_config_update(current, patch, currently_enabled)
                .await
        },
        None => {
            astrcode_bundled_extensions::apply_bundled_extension_config_update(
                extension_id,
                current,
                patch,
                currently_enabled,
            )
            .await
        },
    }
}

fn default_extension_config_view(
    extension_id: &str,
    enabled: bool,
    raw_config: serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "extensionId": extension_id,
        "enabled": enabled,
        "config": redact_secret_fields(raw_config),
    })
}

fn extension_config_mutation_error_response(error: ExtensionError) -> Response {
    match error {
        ExtensionError::InvalidInput { message, .. } => {
            bad_request_response("invalid_input", message)
        },
        ExtensionError::Config(error) => bad_request_response("invalid_extension_config", error),
        other => internal_error_response("extension_config_update_failed", other),
    }
}

fn redact_secret_fields(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let redacted = map
                .into_iter()
                .map(|(k, v)| {
                    let lower = k.to_ascii_lowercase();
                    let is_secret = !lower.ends_with("env")
                        && (lower.contains("token")
                            || lower.contains("secret")
                            || lower.contains("apikey")
                            || lower.contains("password"));
                    if is_secret {
                        (k, serde_json::json!({ "redacted": true }))
                    } else {
                        (k, redact_secret_fields(v))
                    }
                })
                .collect();
            serde_json::Value::Object(redacted)
        },
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(redact_secret_fields).collect())
        },
        other => other,
    }
}

fn extension_http_method(method: &Method) -> Option<ExtensionHttpMethod> {
    match *method {
        Method::GET => Some(ExtensionHttpMethod::Get),
        Method::POST => Some(ExtensionHttpMethod::Post),
        Method::PUT => Some(ExtensionHttpMethod::Put),
        Method::PATCH => Some(ExtensionHttpMethod::Patch),
        Method::DELETE => Some(ExtensionHttpMethod::Delete),
        _ => None,
    }
}

async fn collect_extensions(state: &HttpState) -> Vec<ExtensionStateDto> {
    let effective = state.app.runtime().config_manager().read_effective();
    let runner = state.app.runtime().extension_runner();
    let registry = runner.registry_snapshot().await;
    let declarations: BTreeMap<_, _> = registry
        .extensions
        .into_iter()
        .map(|declaration| (declaration.id.clone(), declaration))
        .collect();
    let loaded_set: BTreeSet<_> = declarations
        .iter()
        .filter(|(_, d)| {
            d.blocked_reasons.is_empty()
                && !matches!(
                    d.runtime_state,
                    astrcode_extensions::runner::ExtensionRuntimeState::Failed
                        | astrcode_extensions::runner::ExtensionRuntimeState::Stopped
                )
        })
        .map(|(id, _)| id.clone())
        .collect();
    let diagnostics = runner.diagnostics_snapshot();
    let bundled_set: BTreeSet<_> = astrcode_bundled_extensions::bundled_extension_ids()
        .into_iter()
        .map(str::to_string)
        .collect();

    let mut ids: BTreeSet<String> = declarations.keys().cloned().collect();
    ids.extend(bundled_set.iter().cloned());
    ids.extend(effective.extensions.extension_states.keys().cloned());
    ids.extend(diagnostics.keys().cloned());

    ids.into_iter()
        .map(|extension_id| {
            let source = if bundled_set.contains(&extension_id) {
                ExtensionSourceDto::Builtin
            } else if declarations.contains_key(&extension_id) {
                ExtensionSourceDto::Disk
            } else {
                ExtensionSourceDto::Unknown
            };
            ExtensionStateDto {
                enabled: astrcode_bundled_extensions::extension_enabled(
                    &effective.extensions.extension_states,
                    &extension_id,
                ),
                loaded: loaded_set.contains(&extension_id),
                declaration: declarations
                    .get(&extension_id)
                    .cloned()
                    .map(extension_declaration_dto),
                diagnostics: diagnostics
                    .get(&extension_id)
                    .cloned()
                    .map(extension_diagnostics_dto),
                extension_id,
                source,
            }
        })
        .collect()
}

fn extension_declaration_dto(
    declaration: astrcode_extensions::runner::ExtensionDeclarationSnapshot,
) -> ExtensionDeclarationDto {
    let id = declaration.id.clone();
    ExtensionDeclarationDto {
        services: declaration
            .services
            .iter()
            .map(ToString::to_string)
            .collect(),
        dependencies: declaration
            .dependencies
            .iter()
            .map(|d| astrcode_protocol::http::ExtensionServiceDependencyDto {
                service: d.service.to_string(),
                kind: match d.kind {
                    astrcode_extension_sdk::extension::DependencyKind::Required => {
                        astrcode_protocol::http::ExtensionDependencyKindDto::Required
                    },
                    astrcode_extension_sdk::extension::DependencyKind::Optional => {
                        astrcode_protocol::http::ExtensionDependencyKindDto::Optional
                    },
                },
            })
            .collect(),
        service_permissions: declaration
            .service_permissions
            .iter()
            .map(ToString::to_string)
            .collect(),
        blocked_reasons: declaration
            .blocked_reasons
            .into_iter()
            .map(service_block_to_dto)
            .collect(),
        id: declaration.id,
        capabilities: declaration
            .capabilities
            .into_iter()
            .map(extension_capability_to_dto)
            .collect(),
        required_transport_features: declaration
            .required_transport_features
            .into_iter()
            .map(transport_feature_to_dto)
            .collect(),
        tools: declaration.tools.into_iter().map(Into::into).collect(),
        dynamic_tools: declaration.dynamic_tools,
        commands: declaration
            .commands
            .into_iter()
            .map(|command| slash_command_to_dto(&id, command))
            .collect(),
        dynamic_commands: declaration.dynamic_commands,
        keybindings: declaration
            .keybindings
            .into_iter()
            .map(keybinding_to_dto)
            .collect(),
        status_items: declaration
            .status_items
            .into_iter()
            .map(status_item_to_dto)
            .collect(),
        custom_events: declaration
            .custom_events
            .into_iter()
            .map(custom_event_declaration_to_dto)
            .collect(),
        custom_event_subscriptions: declaration
            .custom_event_subscriptions
            .into_iter()
            .map(custom_event_subscription_to_dto)
            .collect(),
        http_routes: declaration
            .http_routes
            .into_iter()
            .map(extension_http_route_dto)
            .collect(),
        workbench_views: declaration
            .workbench_views
            .into_iter()
            .map(workbench_view_to_dto)
            .collect(),
    }
}

fn extension_http_route_dto(
    route: astrcode_extension_sdk::extension::ExtensionHttpRoute,
) -> ExtensionHttpRouteDto {
    ExtensionHttpRouteDto {
        method: extension_http_method_to_dto(route.method),
        path: route.path,
        authenticated: route.access == ExtensionHttpAccess::Authenticated,
        description: route.description,
        max_body_bytes: route.max_body_bytes,
    }
}

fn extension_diagnostics_dto(
    diagnostics: astrcode_extensions::runner::ExtensionDiagnostics,
) -> ExtensionDiagnosticsDto {
    ExtensionDiagnosticsDto {
        load: extension_stage_diagnostics_dto(diagnostics.load),
        register: extension_stage_diagnostics_dto(diagnostics.register),
        start: extension_stage_diagnostics_dto(diagnostics.start),
        hook_calls: diagnostics.hook_calls,
        hook_timeouts: diagnostics.hook_timeouts,
        last_hook: diagnostics.last_hook,
        last_duration_ms: diagnostics.last_duration_ms,
        last_error: diagnostics.last_error,
    }
}

fn extension_stage_diagnostics_dto(
    diagnostics: ExtensionStageDiagnostics,
) -> ExtensionStageDiagnosticsDto {
    ExtensionStageDiagnosticsDto {
        status: match diagnostics.status {
            ExtensionStageStatus::Unknown => ExtensionStageStatusDto::Unknown,
            ExtensionStageStatus::Running => ExtensionStageStatusDto::Running,
            ExtensionStageStatus::Succeeded => ExtensionStageStatusDto::Succeeded,
            ExtensionStageStatus::Failed => ExtensionStageStatusDto::Failed,
            ExtensionStageStatus::Skipped => ExtensionStageStatusDto::Skipped,
        },
        duration_ms: diagnostics.duration_ms,
        error: diagnostics.error,
    }
}

fn service_block_to_dto(
    reason: astrcode_extensions::runner::ServiceBlockReason,
) -> astrcode_protocol::http::ExtensionServiceBlockDto {
    use astrcode_extensions::runner::ServiceBlockReason as Reason;
    use astrcode_protocol::http::ExtensionServiceBlockDto as Dto;
    match reason {
        Reason::MissingService { service } => Dto::MissingService {
            service: service.to_string(),
        },
        Reason::ProviderConflict { service, providers } => Dto::ProviderConflict {
            service: service.to_string(),
            providers,
        },
        Reason::DependencyCycle { members } => Dto::DependencyCycle { members },
        Reason::DependencyBlocked { provider } => Dto::DependencyBlocked { provider },
    }
}
