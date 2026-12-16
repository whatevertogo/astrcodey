//! LLM host capabilities.

use std::sync::Arc;

use astrcode_core::{
    llm::{
        LlmCachePolicy, LlmError, LlmEvent, LlmMessage, LlmProvider, LlmRequest,
        ModelProviderResolver,
    },
    tool::ToolDefinition,
    types::SessionId,
};
use astrcode_extension_sdk::{
    extension::ExtensionCapability,
    host::{
        HostAvailableModel, HostListModelsOutput, HostLlmChatOutput, HostLlmChatRequest,
        HostLlmSessionPrefix, HostLlmUsage, HostOperation,
        internal::{HostOperationGroup, llm_messages_from_wire, operations},
    },
    wire::{ErrorPayload, WireErrorCode, protocol::ModelStreamEvent},
};
use astrcode_s5r_runtime::ModelEventStream;
use astrcode_storage::SessionReader;
use futures_util::StreamExt;
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    HOST_INVOKE_TIMEOUT, HostPayload, InvokeContext, backend_unavailable, invalid_group_operation,
    route_ops, wire_payload,
};

/// Host-assembled session prefix ready to prepend before an extension's follow-up prompt so the
/// outbound provider request can hit the main conversation's KV cache.
pub struct PreparedSessionPrefix {
    pub provider: Arc<dyn LlmProvider>,
    pub model_label: String,
    pub messages: Vec<Arc<LlmMessage>>,
    pub tools: Arc<[ToolDefinition]>,
    pub deferred_tools: Arc<[ToolDefinition]>,
    pub durable_prefix_len: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum SessionPrefixError {
    #[error("session not found: {0}")]
    NotFound(String),
    #[error("invalid session prefix cursor: {0}")]
    InvalidCursor(String),
    #[error("{0}")]
    Internal(String),
}

/// Runtime-provided resolver that builds a cache-aligned prefix for a session without exposing
/// runtime/session internals inside `astrcode-extensions`.
#[async_trait::async_trait]
pub trait SessionPrefixResolver: Send + Sync {
    async fn resolve_session_prefix(
        &self,
        session_id: &SessionId,
        cursor: Option<&str>,
    ) -> Result<PreparedSessionPrefix, SessionPrefixError>;
}

pub(super) struct LlmGroup {
    default_llm: Option<Arc<dyn LlmProvider>>,
    model_resolver: Option<Arc<dyn ModelProviderResolver>>,
    session_prefix: Option<Arc<dyn SessionPrefixResolver>>,
    session_reader: Option<Arc<dyn SessionReader>>,
}

impl LlmGroup {
    pub(super) fn new(
        default_llm: Option<Arc<dyn LlmProvider>>,
        model_resolver: Option<Arc<dyn ModelProviderResolver>>,
        session_prefix: Option<Arc<dyn SessionPrefixResolver>>,
        session_reader: Option<Arc<dyn SessionReader>>,
    ) -> Self {
        Self {
            default_llm,
            model_resolver,
            session_prefix,
            session_reader,
        }
    }

    pub(super) async fn invoke(
        &self,
        operation: HostOperation,
        input: HostPayload,
        ctx: &InvokeContext,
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
                    self.prepare_chat_request(request, ctx).await?;
                run_chat_until_deadline(
                    run_host_llm_chat(&*provider, &model_label, request),
                    &model_label,
                    ctx.cancel_token.as_ref(),
                )
                .await
            },
        )
    }

    pub(super) async fn invoke_event_stream(
        &self,
        operation: HostOperation,
        input: Value,
        ctx: &InvokeContext,
    ) -> Result<ModelEventStream, ErrorPayload> {
        if operation != HostOperation::LlmChat {
            return Err(invalid_group_operation(operation, HostOperationGroup::Llm));
        }
        let (provider, model_label, request) = self.prepare_chat(input, ctx).await?;
        let receiver = run_chat_until_deadline(
            async {
                provider
                    .generate_request(request)
                    .await
                    .map_err(llm_error_payload)
            },
            &model_label,
            ctx.cancel_token.as_ref(),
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
                                input_tokens: usage.total_input_tokens(),
                                output_tokens: usage.output_tokens.unwrap_or(0),
                                cached_input_tokens: usage.cached_input_tokens,
                                cache_creation_input_tokens: usage.cache_creation_input_tokens,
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

    async fn prepare_chat(
        &self,
        input: Value,
        ctx: &InvokeContext,
    ) -> Result<(Arc<dyn LlmProvider>, String, LlmRequest), ErrorPayload> {
        let request = serde_json::from_value::<HostLlmChatRequest>(input).map_err(|error| {
            ErrorPayload::new(
                WireErrorCode::InvalidInput,
                format!("invalid llm.chat request: {error}"),
            )
        })?;
        self.prepare_chat_request(request, ctx).await
    }

    async fn prepare_chat_request(
        &self,
        request: HostLlmChatRequest,
        ctx: &InvokeContext,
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

        if let Some(prefix_req) = request.session_prefix {
            if profile_name.is_some() || model_id.is_some() {
                return Err(ErrorPayload::new(
                    WireErrorCode::InvalidInput,
                    "sessionPrefix cannot be combined with explicit profileName or modelId",
                ));
            }
            return self
                .prepare_session_prefix_request(
                    prefix_req,
                    request.messages,
                    request.max_output_tokens,
                    ctx,
                )
                .await;
        }

        let ctx_provider = ctx.llm_provider.as_ref();
        let ctx_model_id = ctx.model_id.as_deref();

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

    async fn prepare_session_prefix_request(
        &self,
        prefix_req: HostLlmSessionPrefix,
        appended_messages: Vec<astrcode_extension_sdk::host::HostLlmMessage>,
        max_output_tokens: Option<usize>,
        ctx: &InvokeContext,
    ) -> Result<(Arc<dyn LlmProvider>, String, LlmRequest), ErrorPayload> {
        let target_session_id = prefix_req.session_id.trim();
        if target_session_id.is_empty() {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                "sessionPrefix.sessionId must not be empty",
            ));
        }
        self.authorize_session_prefix(target_session_id, ctx)
            .await?;

        let resolver = self
            .session_prefix
            .as_ref()
            .ok_or_else(|| backend_unavailable("session prefix resolver not configured"))?;
        let sid = SessionId::new(target_session_id);
        let prepared = resolver
            .resolve_session_prefix(&sid, prefix_req.cursor.as_deref())
            .await
            .map_err(|error| match error {
                SessionPrefixError::NotFound(msg) => {
                    ErrorPayload::new(WireErrorCode::SessionNotFound, msg)
                },
                SessionPrefixError::InvalidCursor(msg) => {
                    ErrorPayload::new(WireErrorCode::InvalidInput, msg)
                },
                SessionPrefixError::Internal(msg) => {
                    ErrorPayload::new(WireErrorCode::DispatchFailed, msg)
                },
            })?;

        let mut combined = prepared.messages;
        combined.extend(
            llm_messages_from_wire(appended_messages)
                .into_iter()
                .map(Arc::new),
        );
        let mut mapped = LlmRequest::new(combined, prepared.tools)
            .with_deferred_tools(prepared.deferred_tools)
            .with_cache_policy(LlmCachePolicy::ConversationPrefix {
                durable_prefix_len: prepared.durable_prefix_len,
            });
        mapped.max_output_tokens = max_output_tokens;
        Ok((prepared.provider, prepared.model_label, mapped))
    }

    async fn authorize_session_prefix(
        &self,
        target_session_id: &str,
        ctx: &InvokeContext,
    ) -> Result<(), ErrorPayload> {
        // Extensions granted `SessionInspect` may read any session; background memory workers
        // invoke `llm.chat` outside a session hook context and rely on this capability gate.
        if ctx
            .declared_capabilities
            .contains(&ExtensionCapability::SessionInspect)
        {
            return Ok(());
        }
        if ctx
            .session_id
            .as_deref()
            .is_some_and(|session_id| session_id == target_session_id)
        {
            return Ok(());
        }
        let extension_id = ctx.require_extension_id()?;
        let reader = self
            .session_reader
            .as_ref()
            .ok_or_else(|| backend_unavailable("session_read not configured"))?;
        let sid = SessionId::new(target_session_id);
        let model = tokio::time::timeout(
            HOST_INVOKE_TIMEOUT,
            reader.session_read_model_active_or_recycled(&sid),
        )
        .await
        .map_err(|_| ErrorPayload::new(WireErrorCode::Timeout, "session lookup timed out"))?
        .map_err(wire_payload)?;
        if model.identity.parent.is_none()
            && model.identity.source_extension.as_deref() == Some(extension_id)
        {
            return Ok(());
        }
        Err(ErrorPayload::new(
            WireErrorCode::PermissionDenied,
            "caller is not authorized to reuse this session prefix",
        ))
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
    let mut usage: Option<HostLlmUsage> = None;
    let mut has_tool_calls = false;
    let mut completed = false;
    while let Some(event) = rx.recv().await {
        match event {
            LlmEvent::ContentDelta { delta } => {
                text.push_str(&delta);
            },
            LlmEvent::ToolCallStart { .. } => {
                has_tool_calls = true;
            },
            LlmEvent::Usage { usage: token_usage } => {
                usage = Some(HostLlmUsage {
                    input_tokens: token_usage.total_input_tokens(),
                    output_tokens: token_usage.output_tokens.unwrap_or(0),
                    cached_input_tokens: token_usage.cached_input_tokens,
                    cache_creation_input_tokens: token_usage.cache_creation_input_tokens,
                });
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
        usage,
        has_tool_calls,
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

    #[tokio::test]
    async fn session_prefix_auth_allows_session_inspect_and_propagates_cache_usage() {
        use std::sync::Mutex;

        use astrcode_core::llm::{LlmTokenUsage, ModelLimits};
        use astrcode_extension_sdk::host::{HostLlmContent, HostLlmMessage, HostLlmRole};
        use tokio::sync::mpsc;

        struct EchoLlm {
            seen_requests: Mutex<Vec<LlmRequest>>,
        }
        #[async_trait::async_trait]
        impl LlmProvider for EchoLlm {
            async fn generate_request(
                &self,
                request: LlmRequest,
            ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
                self.seen_requests.lock().unwrap().push(request);
                let (tx, rx) = mpsc::unbounded_channel();
                let _ = tx.send(LlmEvent::ContentDelta {
                    delta: "{\"ops\":[]}".into(),
                });
                let _ = tx.send(LlmEvent::Usage {
                    usage: LlmTokenUsage {
                        input_tokens: Some(1000),
                        cached_input_tokens: Some(850),
                        cache_creation_input_tokens: Some(50),
                        output_tokens: Some(40),
                        ..Default::default()
                    },
                });
                let _ = tx.send(LlmEvent::Done {
                    finish_reason: "stop".into(),
                });
                Ok(rx)
            }
            fn model_limits(&self) -> ModelLimits {
                ModelLimits::testing(1024)
            }
        }

        struct StubPrefixResolver(Arc<EchoLlm>);
        #[async_trait::async_trait]
        impl SessionPrefixResolver for StubPrefixResolver {
            async fn resolve_session_prefix(
                &self,
                _session_id: &SessionId,
                _cursor: Option<&str>,
            ) -> Result<PreparedSessionPrefix, SessionPrefixError> {
                Ok(PreparedSessionPrefix {
                    provider: self.0.clone(),
                    model_label: "session-model".into(),
                    messages: vec![
                        Arc::new(LlmMessage::system("sys-at-cursor")),
                        Arc::new(LlmMessage::user("hi")),
                    ],
                    tools: Arc::from([]),
                    deferred_tools: Arc::from([]),
                    durable_prefix_len: 2,
                })
            }
        }

        let llm = Arc::new(EchoLlm {
            seen_requests: Mutex::new(Vec::new()),
        });
        let group = LlmGroup::new(
            None,
            None,
            Some(Arc::new(StubPrefixResolver(llm.clone()))),
            None,
        );
        let req = HostLlmChatRequest::new(vec![HostLlmMessage {
            role: HostLlmRole::User,
            content: vec![HostLlmContent::Text {
                text: "extract".into(),
            }],
            name: None,
            reasoning_content: None,
        }])
        .with_session_prefix("sess-1", Some("12".into()));

        // Without SessionInspect, background worker (no session_id) is denied.
        let denied_ctx = InvokeContext {
            extension_id: "other.ext".into(),
            declared_capabilities: vec![ExtensionCapability::Model],
            ..Default::default()
        };
        let err = group
            .prepare_chat_request(req.clone(), &denied_ctx)
            .await
            .err()
            .expect("must deny without SessionInspect or ownership");
        assert!(matches!(
            err.code_enum(),
            Some(WireErrorCode::PermissionDenied | WireErrorCode::BackendUnavailable)
        ));

        // With SessionInspect, background memory worker succeeds and sets ConversationPrefix.
        let inspect_ctx = InvokeContext {
            extension_id: "astrcode.memory".into(),
            declared_capabilities: vec![
                ExtensionCapability::Model,
                ExtensionCapability::SessionInspect,
            ],
            ..Default::default()
        };
        let (provider, model_label, mapped) = group
            .prepare_chat_request(req, &inspect_ctx)
            .await
            .expect("SessionInspect caller authorized");
        assert_eq!(model_label, "session-model");
        assert_eq!(
            mapped.cache_policy,
            LlmCachePolicy::ConversationPrefix {
                durable_prefix_len: 2
            }
        );
        assert_eq!(mapped.messages.len(), 3);

        let out = run_host_llm_chat(&*provider, &model_label, mapped)
            .await
            .unwrap();
        let usage = out.usage.expect("usage propagated");
        // Default `LlmInputTokenAccounting::Components` sums uncached + cached + cache_creation.
        assert_eq!(usage.input_tokens, 1900);
        assert_eq!(usage.cached_input_tokens, Some(850));
        assert_eq!(usage.cache_creation_input_tokens, Some(50));
        assert!(!out.has_tool_calls);
    }
}
