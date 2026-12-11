//! LLM host capabilities.

use std::sync::Arc;

use astrcode_core::llm::{LlmError, LlmEvent, LlmProvider, LlmRequest, ModelProviderResolver};
use astrcode_extension_sdk::{
    host::{
        HostAvailableModel, HostListModelsOutput, HostLlmChatOutput, HostLlmChatRequest,
        HostOperation,
        internal::{HostOperationGroup, llm_messages_from_wire, operations},
    },
    wire::{ErrorPayload, WireErrorCode, protocol::ModelStreamEvent},
};
use astrcode_s5r_runtime::ModelEventStream;
use futures_util::StreamExt;
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    HOST_INVOKE_TIMEOUT, HostPayload, backend_unavailable, invalid_group_operation, route_ops,
};

pub(super) struct LlmGroup {
    default_llm: Option<Arc<dyn LlmProvider>>,
    model_resolver: Option<Arc<dyn ModelProviderResolver>>,
}

impl LlmGroup {
    pub(super) fn new(
        default_llm: Option<Arc<dyn LlmProvider>>,
        model_resolver: Option<Arc<dyn ModelProviderResolver>>,
    ) -> Self {
        Self {
            default_llm,
            model_resolver,
        }
    }

    pub(super) async fn invoke(
        &self,
        operation: HostOperation,
        input: HostPayload,
        ctx_provider: Option<&Arc<dyn LlmProvider>>,
        ctx_model_id: Option<&str>,
        cancel_token: Option<&CancellationToken>,
    ) -> Result<HostPayload, ErrorPayload> {
        route_ops!(
            operation,
            input,
            HostOperationGroup::Llm,
            LlmListModels => operations::LlmListModels => |_| async move {
                let models = self
                    .model_resolver
                    .as_ref()
                    .map(|resolver| {
                        resolver
                            .list_models()
                            .into_iter()
                            .map(|entry| HostAvailableModel {
                                profile_name: entry.profile_name,
                                model_id: entry.model_id,
                                provider_kind: entry.provider_kind,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(HostListModelsOutput { models })
            },
            LlmChat => operations::LlmChat => |request| async move {
                let (provider, model_label, request) =
                    self.prepare_chat_request(request, ctx_provider, ctx_model_id)?;
                run_chat_until_deadline(
                    run_host_llm_chat(&*provider, &model_label, request),
                    &model_label,
                    cancel_token,
                )
                .await
            },
        )
    }

    pub(super) async fn invoke_event_stream(
        &self,
        operation: HostOperation,
        input: Value,
        ctx_provider: Option<&Arc<dyn LlmProvider>>,
        ctx_model_id: Option<&str>,
        cancel_token: Option<&CancellationToken>,
    ) -> Result<ModelEventStream, ErrorPayload> {
        if operation != HostOperation::LlmChat {
            return Err(invalid_group_operation(operation, HostOperationGroup::Llm));
        }
        let (provider, model_label, request) =
            self.prepare_chat(input, ctx_provider, ctx_model_id)?;
        let receiver = run_chat_until_deadline(
            async {
                provider
                    .generate_request(request)
                    .await
                    .map_err(llm_error_payload)
            },
            &model_label,
            cancel_token,
        )
        .await?;
        let model = model_label;
        let events = futures_util::stream::unfold(
            (receiver, String::new(), 0u32, false),
            move |(mut receiver, mut content, mut retry_attempt, terminal)| {
                let model = model.clone();
                async move {
                    if terminal {
                        return None;
                    }
                    let event = loop {
                        let Some(event) = receiver.recv().await else {
                            return Some((
                                ModelStreamEvent::Failed {
                                    error: ErrorPayload::new(
                                        WireErrorCode::StreamClosed,
                                        "model provider closed before a terminal event",
                                    ),
                                },
                                (receiver, content, retry_attempt, true),
                            ));
                        };
                        if matches!(event, LlmEvent::ThinkingBlock { .. }) {
                            continue;
                        }
                        break event;
                    };
                    let (event, terminal) = match event {
                        LlmEvent::ThinkingBlock { .. } => unreachable!("filtered above"),
                        LlmEvent::Retrying {
                            attempt, delay_ms, ..
                        } => {
                            retry_attempt = attempt;
                            (ModelStreamEvent::Retrying { attempt, delay_ms }, false)
                        },
                        LlmEvent::RetryRecovered => (
                            ModelStreamEvent::Recovered {
                                attempt: retry_attempt,
                            },
                            false,
                        ),
                        LlmEvent::ContentDelta { delta } => {
                            content.push_str(&delta);
                            (ModelStreamEvent::ContentDelta { content: delta }, false)
                        },
                        LlmEvent::ThinkingDelta { delta } => {
                            (ModelStreamEvent::ThinkingDelta { content: delta }, false)
                        },
                        LlmEvent::ToolCallStart {
                            call_id,
                            name,
                            arguments,
                        } => (
                            ModelStreamEvent::ToolCallStart {
                                tool_call_id: call_id,
                                name,
                                arguments,
                            },
                            false,
                        ),
                        LlmEvent::ToolCallDelta { call_id, delta } => (
                            ModelStreamEvent::ToolCallDelta {
                                tool_call_id: call_id,
                                delta,
                            },
                            false,
                        ),
                        LlmEvent::ToolCallArgumentsCompleted { call_id } => (
                            ModelStreamEvent::ToolCallCompleted {
                                tool_call_id: call_id,
                            },
                            false,
                        ),
                        LlmEvent::Usage { usage } => (
                            ModelStreamEvent::Usage {
                                input_tokens: usage.input_tokens.unwrap_or(0),
                                output_tokens: usage.output_tokens.unwrap_or(0),
                            },
                            false,
                        ),
                        LlmEvent::Done { finish_reason } => (
                            ModelStreamEvent::Completed {
                                output: serde_json::json!({
                                    "content": std::mem::take(&mut content),
                                    "model": model,
                                    "finish_reason": finish_reason,
                                }),
                            },
                            true,
                        ),
                        LlmEvent::Error { message } => (
                            ModelStreamEvent::Failed {
                                error: ErrorPayload::new(WireErrorCode::LlmStreamError, message),
                            },
                            true,
                        ),
                        LlmEvent::Failed { error } => (
                            ModelStreamEvent::Failed {
                                error: llm_error_payload(*error),
                            },
                            true,
                        ),
                    };
                    Some((event, (receiver, content, retry_attempt, terminal)))
                }
            },
        );
        Ok(Box::pin(
            futures_util::stream::once(async { ModelStreamEvent::Started }).chain(events),
        ))
    }

    fn prepare_chat(
        &self,
        input: Value,
        ctx_provider: Option<&Arc<dyn LlmProvider>>,
        ctx_model_id: Option<&str>,
    ) -> Result<(Arc<dyn LlmProvider>, String, LlmRequest), ErrorPayload> {
        let request = serde_json::from_value::<HostLlmChatRequest>(input).map_err(|error| {
            ErrorPayload::new(
                WireErrorCode::InvalidInput,
                format!("invalid llm.chat request: {error}"),
            )
        })?;
        self.prepare_chat_request(request, ctx_provider, ctx_model_id)
    }

    fn prepare_chat_request(
        &self,
        request: HostLlmChatRequest,
        ctx_provider: Option<&Arc<dyn LlmProvider>>,
        ctx_model_id: Option<&str>,
    ) -> Result<(Arc<dyn LlmProvider>, String, LlmRequest), ErrorPayload> {
        if request.messages.is_empty() {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                "messages must contain at least one typed LLM message",
            ));
        }
        if request.max_output_tokens == Some(0) {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                "maxOutputTokens must be greater than zero",
            ));
        }

        let profile_name = request
            .profile_name
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let model_id = request
            .model_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());

        let (provider, model_label) = match (profile_name, model_id) {
            (Some(_), None) => {
                return Err(ErrorPayload::new(
                    WireErrorCode::InvalidInput,
                    "profileName requires modelId",
                ));
            },
            (profile, Some(model_or_preference)) => {
                let resolver = self
                    .model_resolver
                    .as_ref()
                    .ok_or_else(|| backend_unavailable("model resolver not configured"))?;
                let invalid_input =
                    |message: String| ErrorPayload::new(WireErrorCode::InvalidInput, message);
                let (provider, selection) = match profile {
                    Some(profile) => resolver
                        .resolve(profile, model_or_preference)
                        .map_err(invalid_input)?,
                    None => {
                        let override_ref = resolver
                            .resolve_preference(model_or_preference)
                            .map_err(invalid_input)?;
                        resolver
                            .resolve(&override_ref.profile_name, &override_ref.model_id)
                            .map_err(invalid_input)?
                    },
                };
                (provider, selection.model)
            },
            (None, None) => {
                let provider = ctx_provider
                    .or(self.default_llm.as_ref())
                    .map(Arc::clone)
                    .ok_or_else(|| backend_unavailable("llm not configured"))?;
                let label = ctx_model_id
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        self.model_resolver
                            .as_deref()
                            .and_then(ModelProviderResolver::default_selection)
                            .map(|selection| selection.model)
                    })
                    .unwrap_or_else(|| "llm".to_owned());
                (provider, label)
            },
        };

        let mut mapped = LlmRequest::new(
            llm_messages_from_wire(request.messages)
                .into_iter()
                .map(Arc::new)
                .collect(),
            vec![],
        );
        mapped.max_output_tokens = request.max_output_tokens;
        Ok((provider, model_label, mapped))
    }

    pub(super) fn is_available(&self, ctx_provider: Option<&Arc<dyn LlmProvider>>) -> bool {
        ctx_provider.is_some() || self.default_llm.is_some() || self.model_resolver.is_some()
    }
}

async fn run_chat_until_deadline<T>(
    operation: impl std::future::Future<Output = Result<T, ErrorPayload>>,
    model_label: &str,
    cancel_token: Option<&CancellationToken>,
) -> Result<T, ErrorPayload> {
    super::run_until_deadline(
        operation,
        Instant::now() + HOST_INVOKE_TIMEOUT,
        cancel_token,
        || {
            ErrorPayload::new(
                WireErrorCode::Timeout,
                format!("{model_label}.chat timed out"),
            )
        },
        || ErrorPayload::new(WireErrorCode::Cancelled, "invoke cancelled"),
    )
    .await
}

async fn run_host_llm_chat(
    provider: &dyn LlmProvider,
    model_label: &str,
    request: LlmRequest,
) -> Result<HostLlmChatOutput, ErrorPayload> {
    let mut rx = provider
        .generate_request(request)
        .await
        .map_err(llm_error_payload)?;

    let mut text = String::new();
    let mut completed = false;
    while let Some(event) = rx.recv().await {
        match event {
            LlmEvent::ContentDelta { delta } => {
                text.push_str(&delta);
            },
            LlmEvent::Done { .. } => {
                completed = true;
                break;
            },
            LlmEvent::Error { message } => {
                let mut payload = ErrorPayload::new(WireErrorCode::LlmStreamError, message);
                payload.details = Some(Box::new(serde_json::json!({ "kind": "stream_error" })));
                return Err(payload);
            },
            LlmEvent::Failed { error } => return Err(llm_error_payload(*error)),
            _ => {},
        }
    }
    if !completed {
        return Err(ErrorPayload::new(
            WireErrorCode::StreamClosed,
            "model provider closed before a terminal event",
        ));
    }
    Ok(HostLlmChatOutput {
        content: text,
        model: model_label.to_owned(),
    })
}

fn llm_error_payload(error: LlmError) -> ErrorPayload {
    let details = serde_json::to_value(&error).ok();
    let mut payload = super::wire_payload(error);
    payload.details = details.map(Box::new);
    payload
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llm_errors_keep_stable_codes_retryability_and_details() {
        let rate_limited = llm_error_payload(LlmError::RateLimited {
            status: 429,
            retry_after_ms: Some(250),
            message: "slow down".into(),
        });
        assert_eq!(rate_limited.code_enum(), Some(WireErrorCode::RateLimited));
        assert!(rate_limited.retryable);
        assert_eq!(
            rate_limited.details.as_ref().unwrap()["retry_after_ms"],
            250
        );

        let cancelled = llm_error_payload(LlmError::Interrupted);
        assert_eq!(cancelled.code_enum(), Some(WireErrorCode::Cancelled));
        assert!(!cancelled.retryable);
        assert_eq!(cancelled.details.as_ref().unwrap()["kind"], "interrupted");

        let unsupported = llm_error_payload(LlmError::Unsupported {
            message: "counting".into(),
        });
        assert_eq!(unsupported.code_enum(), Some(WireErrorCode::Unsupported));
        assert!(!unsupported.retryable);
    }
}
