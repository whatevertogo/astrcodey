//! Model 列表 / 当前激活 / 连通性测试路由。

use std::sync::Arc;

use astrcode_core::{config::LlmSettings, llm::LlmEvent};
use astrcode_protocol::http::{
    AvailableModelDto, CurrentModelResponseDto, ModelListResponseDto, ModelTestRequest,
    ModelTestResponseDto,
};
use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
};

use crate::http::{HttpState, auth::require_json_content_type, bad_request_response};

pub(in crate::http) async fn get_current_model(State(state): State<HttpState>) -> Response {
    let (raw, eff) = state.app.runtime().config_manager().config_snapshot().await;
    current_model_response(raw.active_profile.clone(), &eff.llm)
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

const MODEL_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

async fn run_model_test(
    provider: &Arc<dyn astrcode_core::llm::LlmProvider>,
    shutdown: &tokio_util::sync::CancellationToken,
) -> ModelTestResponseDto {
    let start = std::time::Instant::now();
    let request_fut = async {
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
                while let Some(event) = rx.recv().await {
                    match event {
                        LlmEvent::Failed { error } => {
                            return ModelTestResponseDto {
                                success: false,
                                message: error.to_string(),
                            };
                        },
                        LlmEvent::Error { message } => {
                            return ModelTestResponseDto {
                                success: false,
                                message,
                            };
                        },
                        _ => {},
                    }
                }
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
    };
    tokio::select! {
        biased;
        () = shutdown.cancelled() => ModelTestResponseDto {
            success: false,
            message: "server is shutting down".into(),
        },
        res = tokio::time::timeout(MODEL_TEST_TIMEOUT, request_fut) => {
            res.unwrap_or_else(|_| ModelTestResponseDto {
                success: false,
                message: format!(
                    "model test timed out after {}s",
                    MODEL_TEST_TIMEOUT.as_secs()
                ),
            })
        },
    }
}

pub(in crate::http) async fn test_model(
    State(state): State<HttpState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(rejection) = require_json_content_type(&headers) {
        return rejection;
    }

    let shutdown = state.app.runtime().shutdown_token();
    let trimmed = body.as_ref();
    if trimmed.iter().all(|b| b.is_ascii_whitespace()) {
        return Json(
            run_model_test(
                &state.app.runtime().config_manager().read_llm_provider(),
                shutdown,
            )
            .await,
        )
        .into_response();
    }

    let request: ModelTestRequest = match serde_json::from_slice(trimmed) {
        Ok(req) => req,
        Err(error) => {
            return bad_request_response(
                "invalid_model_test_request",
                format!("invalid model test request: {error}"),
            );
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
                Ok(provider) => Json(run_model_test(&provider, shutdown).await).into_response(),
                Err(message) => Json(ModelTestResponseDto {
                    success: false,
                    message,
                })
                .into_response(),
            }
        },
        (None, None) => Json(
            run_model_test(
                &state.app.runtime().config_manager().read_llm_provider(),
                shutdown,
            )
            .await,
        )
        .into_response(),
        (Some(_), None) | (None, Some(_)) => bad_request_response(
            "incomplete_model_test_target",
            "profileName and modelId must either both be provided or both be omitted",
        ),
    }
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

#[cfg(test)]
mod tests {
    use astrcode_core::llm::{LlmError, LlmEvent, LlmProvider, LlmRequest, ModelLimits};
    use tokio::sync::mpsc;

    use super::*;

    struct ScriptedTestProvider {
        events: Vec<LlmEvent>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for ScriptedTestProvider {
        async fn generate_request(
            &self,
            _request: LlmRequest,
        ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
            let (tx, rx) = mpsc::unbounded_channel();
            for event in &self.events {
                let _ = tx.send(event.clone());
            }
            Ok(rx)
        }

        fn model_limits(&self) -> ModelLimits {
            ModelLimits {
                max_input_tokens: 8192,
                max_output_tokens: 1024,
            }
        }
    }

    #[tokio::test]
    async fn run_model_test_reports_streamed_failed_and_error_events_as_failure() {
        let shutdown = tokio_util::sync::CancellationToken::new();
        let failed_provider: Arc<dyn LlmProvider> = Arc::new(ScriptedTestProvider {
            events: vec![LlmEvent::Failed {
                error: Box::new(LlmError::InvalidApiKey {
                    status: 401,
                    message: "bad key".into(),
                }),
            }],
        });
        let failed = run_model_test(&failed_provider, &shutdown).await;
        assert!(!failed.success);
        assert!(failed.message.contains("bad key"), "{}", failed.message);

        let error_provider: Arc<dyn LlmProvider> = Arc::new(ScriptedTestProvider {
            events: vec![LlmEvent::Error {
                message: "upstream stream aborted".into(),
            }],
        });
        let errored = run_model_test(&error_provider, &shutdown).await;
        assert!(!errored.success);
        assert_eq!(errored.message, "upstream stream aborted");

        let ok_provider: Arc<dyn LlmProvider> = Arc::new(ScriptedTestProvider {
            events: vec![LlmEvent::Done {
                finish_reason: "stop".into(),
            }],
        });
        let ok = run_model_test(&ok_provider, &shutdown).await;
        assert!(ok.success);
        assert!(ok.message.starts_with("ok ("));
    }
}
