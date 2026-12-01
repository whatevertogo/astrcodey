//! Model 列表 / 当前激活 / 连通性测试路由。

use std::sync::Arc;

use astrcode_core::config::LlmSettings;
use astrcode_protocol::http::{
    AvailableModelDto, CurrentModelResponseDto, ModelListResponseDto, ModelTestRequest,
    ModelTestResponseDto,
};
use axum::{
    Json,
    body::Bytes,
    extract::State,
    response::{IntoResponse, Response},
};

use super::super::HttpState;

pub(in crate::http) async fn get_current_model(State(state): State<HttpState>) -> Response {
    let (raw, eff) = state.app.runtime().config_manager().config_snapshot().await;
    current_model_response(raw.active_profile, &eff.llm)
}

pub(in crate::http) async fn list_models(State(state): State<HttpState>) -> Response {
    let raw = state.app.runtime().config_manager().raw_config_snapshot();
    let models: Vec<AvailableModelDto> = raw
        .profiles
        .iter()
        .flat_map(|p| {
            p.models.iter().map(|m| AvailableModelDto {
                profile_name: p.name.clone(),
                model_id: m.id.clone(),
                provider_kind: p.provider_kind.clone(),
                wire_format: p.wire_format.into(),
            })
        })
        .collect();
    Json(ModelListResponseDto { models }).into_response()
}

async fn run_model_test(
    provider: &Arc<dyn astrcode_core::llm::LlmProvider>,
) -> ModelTestResponseDto {
    let start = std::time::Instant::now();
    match provider
        .generate_request(astrcode_core::llm::LlmRequest::new(
            vec![std::sync::Arc::new(astrcode_core::llm::LlmMessage::user(
                "Hi",
            ))],
            vec![],
        ))
        .await
    {
        Ok(mut rx) => {
            while rx.recv().await.is_some() {}
            ModelTestResponseDto {
                success: true,
                message: format!("ok ({}ms)", start.elapsed().as_millis()),
            }
        },
        Err(error) => ModelTestResponseDto {
            success: false,
            message: error.to_string(),
        },
    }
}

pub(in crate::http) async fn test_model(State(state): State<HttpState>, body: Bytes) -> Response {
    let trimmed = body.as_ref();
    if trimmed.iter().all(|b| b.is_ascii_whitespace()) {
        return Json(
            run_model_test(&state.app.runtime().config_manager().read_llm_provider()).await,
        )
        .into_response();
    }

    let request: ModelTestRequest = match serde_json::from_slice(trimmed) {
        Ok(req) => req,
        Err(error) => {
            return Json(ModelTestResponseDto {
                success: false,
                message: format!("invalid model test request: {error}"),
            })
            .into_response();
        },
    };

    match (
        request
            .profile_name
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty()),
        request
            .model_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty()),
    ) {
        (Some(profile_name), Some(model_id)) => {
            match state
                .app
                .runtime()
                .config_manager()
                .build_provider_for_model(profile_name, model_id)
            {
                Ok(provider) => Json(run_model_test(&provider).await).into_response(),
                Err(message) => Json(ModelTestResponseDto {
                    success: false,
                    message,
                })
                .into_response(),
            }
        },
        _ => Json(run_model_test(&state.app.runtime().config_manager().read_llm_provider()).await)
            .into_response(),
    }
}

pub(in crate::http) async fn get_small_current_model(State(state): State<HttpState>) -> Response {
    let (raw, eff) = state.app.runtime().config_manager().config_snapshot().await;
    let profile_name = match (&raw.active_small_profile, &raw.active_small_model) {
        (Some(p), Some(_)) => p.clone(),
        _ => raw.active_profile.clone(),
    };
    current_model_response(profile_name, &eff.small_llm)
}

fn current_model_response(profile_name: String, model: &LlmSettings) -> Response {
    Json(CurrentModelResponseDto {
        profile_name,
        model_id: model.model_id.clone(),
        provider_kind: model.provider_kind.clone(),
        wire_format: model.wire_format.into(),
    })
    .into_response()
}

pub(in crate::http) async fn test_small_model(State(state): State<HttpState>) -> Response {
    Json(
        run_model_test(
            &state
                .app
                .runtime()
                .config_manager()
                .read_small_llm_provider(),
        )
        .await,
    )
    .into_response()
}
